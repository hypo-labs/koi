//! Cancellable preparation jobs. No child inherits the wizard's terminal.
use anyhow::{bail, Context, Result};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, sync::mpsc::UnboundedSender};
use tori::{AgentConnector, PermissionMode, ProgressEvent, TurnRequest};
use yokai::{config::RunConfig, ModelTier};

pub(super) type Logs = UnboundedSender<String>;

struct Process {
    child: tokio::process::Child,
    group: Option<u32>,
}
impl Drop for Process {
    fn drop(&mut self) {
        // All local descendants share this job's group, including shell pipelines.
        #[cfg(unix)]
        if let Some(pid) = self.group {
            // Freeze the shell before terminating its group: otherwise cancellation can
            // race a fork and leave the newly-created descendant outside kill's snapshot.
            // SAFETY: these POSIX calls use our child's PID; waitid observes without reaping.
            unsafe {
                if libc::kill(-(pid as i32), libc::SIGSTOP) == 0 {
                    let mut status = std::mem::zeroed::<libc::siginfo_t>();
                    libc::waitid(
                        libc::P_PID,
                        pid,
                        &mut status,
                        libc::WSTOPPED | libc::WEXITED | libc::WNOWAIT,
                    );
                    libc::kill(-(pid as i32), libc::SIGKILL);
                    libc::waitid(libc::P_PID, pid, &mut status, libc::WEXITED | libc::WNOWAIT);
                    // A fork already in the kernel can become visible after the first group
                    // signal. Once the leader has exited it cannot create more children.
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
        }
        let _ = self.child.start_kill();
    }
}

pub(super) async fn command(
    program: &Path,
    args: &[String],
    repo: &Path,
    timeout: Option<Duration>,
    logs: &Logs,
) -> Result<(Option<i32>, String)> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let child = cmd
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;
    let mut child = Process {
        group: child.id(),
        child,
    };
    let mut stdout = child.child.stdout.take().context("missing stdout")?;
    let mut stderr = child.child.stderr.take().context("missing stderr")?;
    let work = async {
        let mut out = [0; 4096];
        let mut err = [0; 4096];
        let (mut out_open, mut err_open) = (true, true);
        let mut tail = String::new();
        while out_open || err_open {
            let bytes = tokio::select! {
                n = stdout.read(&mut out), if out_open => { let n = n?; out_open = n > 0; out[..n].to_vec() },
                n = stderr.read(&mut err), if err_open => { let n = n?; err_open = n > 0; err[..n].to_vec() },
            };
            let chunk = String::from_utf8_lossy(&bytes);
            let _ = logs.send(chunk.to_string());
            tail.push_str(&chunk);
            if tail.len() > 128 * 1024 {
                let mut boundary = tail.len() - 128 * 1024;
                while !tail.is_char_boundary(boundary) {
                    boundary += 1;
                }
                tail.drain(..boundary);
            }
        }
        Ok::<_, anyhow::Error>((child.child.wait().await?.code(), tail))
    };
    match timeout {
        Some(limit) => tokio::time::timeout(limit, work)
            .await
            .context("job timed out; process group stopped")?,
        None => work.await,
    }
}

pub(super) async fn propose<T: serde::de::DeserializeOwned>(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    prompt: String,
    logs: &Logs,
) -> Result<T> {
    match propose_once(cfg, connector, prompt.clone(), logs).await {
        Ok(proposal) => Ok(proposal),
        // A login error, a refusal or a cancel is not a bad proposal: a retry
        // would hit the same wall (ADR-0070) or undo the user's cancel.
        Err(stop) if stop.downcast_ref::<yokai::turn_policy::RunStop>().is_some() => Err(stop),
        Err(first) => {
            let _ = logs.send(format!("\nProposal failed: {first:#}\nRetrying once with the same read-only permissions…\n"));
            let retry = format!("{prompt}\nThe previous attempt failed: {first:#}. Return the requested JSON field types exactly. Do not execute checks, edit files, or remove failing checks to resolve this error.");
            propose_once(cfg, connector, retry, logs)
                .await
                .context("proposal failed after one automatic retry")
        }
    }
}

async fn propose_once<T: serde::de::DeserializeOwned>(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    prompt: String,
    logs: &Logs,
) -> Result<T> {
    let candidate = cfg
        .preferred_candidate(yokai::config::RoleKind::Plan, ModelTier::Medium)
        .context("no configured preparation candidate")?;
    let mut options = cfg.session_options.clone();
    if let Some(speed) = &candidate.speed {
        options.insert("fast".into(), speed.clone());
    }
    let (tx, mut rx) = tori::progress_channel();
    let turn = connector.run_turn(
        TurnRequest {
            cancel: None,
            continuation_prompt: None,
            repo: cfg.repo.clone(),
            agent: candidate.agent.clone(),
            model: candidate.model.clone(),
            effort: candidate.effort.clone(),
            session_options: options,
            timeout: cfg.agent_timeout,
            prompt,
            permission: PermissionMode::ApproveReads,
            live_session_path: None,
            live_session_role: None,
            resume_session_id: None,
            keep_open: None,
            images: Default::default(),
        },
        tx,
    );
    tokio::pin!(turn);
    let mut output = String::new();
    let mut open = true;
    let result = loop {
        tokio::select! {
            result = &mut turn => break result?,
            event = rx.recv(), if open => match event {
                Some(event) => collect(event, &mut output, logs),
                None => open = false,
            }
        }
    };
    while let Ok(event) = rx.try_recv() {
        collect(event, &mut output, logs);
    }
    let mut result = result;
    result.agent.get_or_insert_with(|| candidate.agent.clone());
    yokai::turn_policy::check(&result)?;
    if result.stop_reason == Some(tori::StopReason::Refusal) {
        return Err(yokai::turn_policy::RunStop::Refused(format!(
            "`{}` refused to write this proposal (stop reason: refusal) — adjust the request (r) or edit the draft by hand",
            candidate.agent
        ))
        .into());
    }
    if result.is_error {
        bail!(
            "agent proposal failed: {}",
            result.error.unwrap_or_default()
        );
    }
    parse_proposal(&output).context("agent returned an invalid proposal; request revision or retry")
}

fn parse_proposal<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    // ACP streams narration and the final answer through the same AgentText events.
    // Deserialize exactly one object, allowing prose/fences around it. Never search
    // inside a broken response for a nested object that happens to match the schema.
    let start = text
        .find(['{', '['])
        .context("no JSON proposal found; return one JSON object")?;
    let json = &text[start..];
    if !json.starts_with('{') {
        bail!("expected one JSON object, not an array or bracketed response");
    }
    let mut stream = serde_json::Deserializer::from_str(json).into_iter::<T>();
    let proposal = stream.next().context("empty JSON proposal")??;
    if json[stream.byte_offset()..].contains(['{', '}', '[', ']']) {
        bail!("ambiguous proposal: return exactly one JSON object without other JSON examples");
    }
    Ok(proposal)
}

fn collect(event: ProgressEvent, output: &mut String, logs: &Logs) {
    match event {
        ProgressEvent::AgentText(chunk) => {
            output.push_str(&chunk);
            let _ = logs.send(chunk);
        }
        ProgressEvent::TurnRestarted => output.clear(),
        // Only a call's start is a new activity; its updates stay quiet.
        ProgressEvent::ToolCall(tc) if tc.started => {
            let title = tc.title.as_deref().unwrap_or_default();
            let kind = tc.kind.map_or("", |k| k.as_str());
            let _ = logs.send(format!("Reading: {title} {kind}\n"));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENSOR_JSON: &str = r##"{"rationale":"Reuse project commands","scripts":{"10-test.sh":{"content":"#!/bin/sh\nprintf '%s\\n' \"{}[]\\\"\"\nnpm test\n","source":"package.json: scripts.test","covers":"unit tests","prerequisites":[]}},"removals":{},"gaps":[],"exclusions":[]}"##;

    #[test]
    fn proposal_accepts_bare_fenced_and_narrated_json_without_changing_scripts() {
        for response in [
            SENSOR_JSON.to_owned(),
            format!("```json\n{SENSOR_JSON}\n```"),
            format!("```\n{SENSOR_JSON}\n```"),
            format!("I'll inspect package.json.\nHere is the proposal:\n{SENSOR_JSON}"),
            format!("Repository inspected.\n```json\n{SENSOR_JSON}\n```\nReady for review."),
        ] {
            let proposal: crate::sensor_setup::Proposal = parse_proposal(&response).unwrap();
            let expected: crate::sensor_setup::Proposal =
                serde_json::from_str(SENSOR_JSON).unwrap();
            assert_eq!(
                proposal.scripts["10-test.sh"].content,
                expected.scripts["10-test.sh"].content
            );
        }
    }

    #[test]
    fn proposal_accepts_narrated_phase_assessments() {
        let choices: std::collections::BTreeMap<String, yokai::config::PhaseOverride> =
            parse_proposal(
                r#"Assessment complete: {"P2":{"tier":"high","reason":"Shared invariants"}}"#,
            )
            .unwrap();
        assert_eq!(choices["P2"].tier, Some(ModelTier::High));
    }

    #[test]
    fn proposal_rejects_multiple_objects_instead_of_selecting_one() {
        let error = parse_proposal::<crate::sensor_setup::Proposal>(&format!(
            "Example:\n{SENSOR_JSON}\nFinal:\n{SENSOR_JSON}"
        ))
        .err()
        .unwrap();
        assert!(error.to_string().contains("ambiguous proposal"));
    }

    #[test]
    fn proposal_rejects_broken_or_wrapped_json_without_salvaging_nested_objects() {
        for response in [
            format!("{{broken: {SENSOR_JSON}}}"),
            format!("[{SENSOR_JSON}]"),
            format!("{{\"proposal\":{SENSOR_JSON}}}"),
            format!("{SENSOR_JSON}\n{{\"unfinished\":"),
            SENSOR_JSON[..SENSOR_JSON.len() - 1].to_owned(),
        ] {
            assert!(parse_proposal::<crate::sensor_setup::Proposal>(&response).is_err());
        }
    }

    #[test]
    fn proposal_keeps_schema_validation_after_removing_narration() {
        let error = parse_proposal::<crate::sensor_setup::Proposal>(
            "Here is the proposal: {\"rationale\":\"Missing scripts\"}",
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("missing field"));
    }

    #[test]
    fn proposal_reports_missing_json_clearly() {
        let error =
            parse_proposal::<crate::sensor_setup::Proposal>("I could not inspect the repo.")
                .err()
                .unwrap();
        assert!(error.to_string().contains("no JSON proposal found"));
    }

    #[test]
    fn restarted_turn_discards_old_proposals() {
        let (logs, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut output = String::new();
        collect(
            ProgressEvent::AgentText(SENSOR_JSON.into()),
            &mut output,
            &logs,
        );
        collect(ProgressEvent::TurnRestarted, &mut output, &logs);
        collect(
            ProgressEvent::AgentText(SENSOR_JSON.into()),
            &mut output,
            &logs,
        );
        assert!(parse_proposal::<crate::sensor_setup::Proposal>(&output).is_ok());
    }

    #[tokio::test]
    async fn cancellation_kills_shell_descendants_before_they_can_write() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_owned();
        let marker = repo.join("unexpected");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            command(
                Path::new("bash"),
                &[
                    "-c".into(),
                    "echo started; (sleep 1; touch unexpected) & wait".into(),
                ],
                &repo,
                None,
                &tx,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        task.abort();
        let _ = task.await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(!marker.exists());
    }
    #[tokio::test]
    async fn stdout_and_stderr_stream_before_job_completion() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_owned();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            command(
                Path::new("bash"),
                &["-c".into(), "echo out; echo err >&2; sleep 1".into()],
                &repo,
                None,
                &tx,
            )
            .await
        });
        let chunk = rx.recv().await.unwrap();
        assert!(!chunk.is_empty());
        assert!(!task.is_finished());
        let (code, text) = task.await.unwrap().unwrap();
        assert_eq!(code, Some(0));
        assert!(text.contains("out") && text.contains("err"));
    }
}
