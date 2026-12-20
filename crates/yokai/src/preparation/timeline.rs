//! Navigation is separate from job ownership: inspecting a step never redirects a job.
use super::*;
use ratatui::text::Span;
use yokai::tui::Theme;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum State {
    #[default]
    Pending,
    Working,
    Review,
    Complete,
    Failed,
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fixture, render};
    use super::*;

    fn terminal() -> DefaultTerminal {
        ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout())).unwrap()
    }
    async fn press(wizard: &mut Wizard, code: KeyCode) {
        wizard
            .handle(
                Event::Key(event::KeyEvent::new(code, event::KeyModifiers::NONE)),
                &mut terminal(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn timeline_clicks_preserve_drafts_and_do_not_restart_work() {
        let (_dir, overrides) = fixture();
        let mut wizard = Wizard::new(&overrides, false, false).unwrap();
        wizard
            .sensors
            .as_mut()
            .unwrap()
            .proposal
            .scripts
            .get_mut("10-check.sh")
            .unwrap()
            .content = "bash reviewed.sh\n".into();
        wizard.changed(Step::Sensors);
        render(&mut wizard, 80, 24);
        let hit = wizard
            .trail
            .hits
            .iter()
            .find(|(_, step)| *step == Step::Runtime)
            .unwrap()
            .0;
        wizard
            .handle(
                Event::Mouse(event::MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: hit.x,
                    row: hit.y,
                    modifiers: event::KeyModifiers::NONE,
                }),
                &mut terminal(),
            )
            .await
            .unwrap();
        press(&mut wizard, KeyCode::Char('a')).await;
        let agent = wizard.runtime.agent.clone();
        press(&mut wizard, KeyCode::Char('3')).await;
        wizard.advance().unwrap();
        assert_eq!(
            wizard.sensors.as_ref().unwrap().proposal.scripts["10-check.sh"].content,
            "bash reviewed.sh\n"
        );
        assert!(wizard.pending.is_none());
        press(&mut wizard, KeyCode::Char('1')).await;
        assert_eq!(wizard.runtime.agent, agent);
        assert_eq!(wizard.trail.states[0], State::Review);
    }

    #[tokio::test]
    async fn finishing_a_job_during_inspection_keeps_focus_and_requires_approval() {
        let (_dir, overrides) = fixture();
        let before = std::fs::read(overrides.working_folder.join("yokai.yml")).unwrap();
        let mut wizard = Wizard::new(&overrides, false, false).unwrap();
        wizard.select(Step::Assessment).unwrap();
        let mut draft = wizard.assessment.as_ref().unwrap().clone();
        draft.choices.get_mut("P2").unwrap().tier = Some(ModelTier::Ultra);
        let (tx, rx) = tokio::sync::oneshot::channel();
        wizard.start(JobKind::Generate, |_| {
            tokio::spawn(async move {
                rx.await.unwrap();
                JobResult::Assessment(draft, Ok(()))
            })
        });
        wizard.visit(Step::Runtime).unwrap();
        assert_eq!(wizard.step, Step::Assessment);
        assert_eq!(wizard.displayed_step(), Step::Runtime);
        tx.send(()).unwrap();
        while wizard.pending.is_some() {
            tokio::task::yield_now().await;
            wizard.poll_job().await;
        }
        assert_eq!(wizard.step, Step::Runtime);
        assert_eq!(wizard.trail.states[Step::Assessment.index()], State::Review);
        wizard.visit(Step::Assessment).unwrap();
        wizard.advance().unwrap();
        assert!(wizard.pending.is_none());
        assert_eq!(
            wizard.assessment.as_ref().unwrap().choices["P2"].tier,
            Some(ModelTier::Ultra)
        );
        assert_eq!(
            std::fs::read(overrides.working_folder.join("yokai.yml")).unwrap(),
            before
        );
        assert!(!wizard.start_requested);
    }

    /// An agent turn that stops on its cancel token (unless `deaf`), like Tori.
    struct CancelAware {
        deaf: bool,
        saw_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl tori::AgentConnector for CancelAware {
        async fn run_turn(
            &self,
            req: tori::TurnRequest,
            _events: tokio::sync::mpsc::Sender<tori::ProgressEvent>,
        ) -> anyhow::Result<tori::TurnSummary> {
            let token = req.cancel.expect("job turns carry a cancel token");
            token.cancelled().await;
            self.saw_cancel
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if self.deaf {
                std::future::pending::<()>().await;
            }
            Ok(yokai::abort::cancelled_summary(&req.agent))
        }
        fn for_parallel(&self) -> Box<dyn tori::AgentConnector> {
            unimplemented!()
        }
    }

    fn start_agent_job(
        wizard: &mut Wizard,
        deaf: bool,
    ) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let saw = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        wizard.connector = std::sync::Arc::new(CancelAware {
            deaf,
            saw_cancel: saw.clone(),
        });
        let connector = wizard.turn_connector();
        let draft = wizard.assessment.clone().unwrap();
        wizard.start(JobKind::Generate, move |_| {
            tokio::spawn(async move {
                let (tx, _rx) = tori::progress_channel();
                let req = tori::TurnRequest {
                    continuation_prompt: None,
                    repo: ".".into(),
                    agent: "cursor".into(),
                    model: None,
                    effort: None,
                    session_options: Default::default(),
                    timeout: None,
                    prompt: "p".into(),
                    permission: tori::PermissionMode::ApproveReads,
                    live_session_path: None,
                    live_session_role: None,
                    resume_session_id: None,
                    keep_open: None,
                    images: Default::default(),
                    cancel: None,
                };
                let r = connector.run_turn(req, tx).await;
                JobResult::Assessment(draft, r.map(|_| ()))
            })
        });
        saw
    }

    #[tokio::test]
    async fn cancel_stops_a_live_agent_turn_gracefully_and_a_second_cancel_forces() {
        let (_dir, overrides) = fixture();
        let mut wizard = Wizard::new(&overrides, false, false).unwrap();
        wizard.select(Step::Assessment).unwrap();
        // Graceful: the first c sends session/cancel and the job winds down.
        let saw = start_agent_job(&mut wizard, false);
        while wizard.pending.as_ref().unwrap().abort.in_flight() == 0 {
            tokio::task::yield_now().await;
        }
        press(&mut wizard, KeyCode::Char('c')).await;
        assert!(wizard.pending.as_ref().unwrap().stopping.is_some());
        assert!(
            wizard.status.contains("press c again to force"),
            "{}",
            wizard.status
        );
        while wizard.pending.is_some() {
            tokio::task::yield_now().await;
            wizard.poll_job().await;
        }
        assert!(saw.load(std::sync::atomic::Ordering::SeqCst));
        assert!(wizard.status.starts_with("Cancelled"), "{}", wizard.status);
        // Force: an agent that ignores the cancel is killed by the second c.
        let saw = start_agent_job(&mut wizard, true);
        while wizard.pending.as_ref().unwrap().abort.in_flight() == 0 {
            tokio::task::yield_now().await;
        }
        press(&mut wizard, KeyCode::Char('c')).await;
        while !saw.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        assert!(wizard.pending.is_some(), "still waiting for the deaf agent");
        press(&mut wizard, KeyCode::Char('c')).await;
        assert!(wizard.pending.is_none());
    }

    #[tokio::test]
    async fn editing_an_inspected_step_cancels_work_and_keeps_the_prior_draft() {
        let (_dir, overrides) = fixture();
        let mut wizard = Wizard::new(&overrides, false, false).unwrap();
        wizard.sensors.as_mut().unwrap().proposal.rationale = "Keep this hand review".into();
        wizard.start(JobKind::Generate, |_| tokio::spawn(std::future::pending()));
        wizard.visit(Step::Runtime).unwrap();
        press(&mut wizard, KeyCode::Char('e')).await;
        assert!(wizard.pending.is_none());
        assert_eq!(wizard.step, Step::Runtime);
        wizard.visit(Step::Sensors).unwrap();
        assert_eq!(
            wizard.sensors.as_ref().unwrap().proposal.rationale,
            "Keep this hand review"
        );
        assert!(!wizard.auto);
    }

    #[tokio::test]
    async fn changing_environment_preserves_check_commands_but_requires_fresh_smoke() {
        let (_dir, overrides) = fixture();
        let mut wizard = Wizard::new(&overrides, false, false).unwrap();
        wizard
            .sensors
            .as_mut()
            .unwrap()
            .proposal
            .scripts
            .get_mut("10-check.sh")
            .unwrap()
            .content = "bash reviewed.sh\n".into();
        wizard.visit(Step::Runtime).unwrap();
        wizard.runtime.environment = 1;
        wizard.runtime.image = "project:reviewed".into();
        wizard.runtime.save(&wizard.cfg).unwrap();
        wizard.runtime_saved().unwrap();
        assert!(!wizard.environment_ready);
        assert_eq!(wizard.trail.states[Step::Sensors.index()], State::Review);
        let draft = wizard.sensors.as_ref().unwrap();
        assert_eq!(
            draft.proposal.scripts["10-check.sh"].content,
            "bash reviewed.sh\n"
        );
        assert_eq!(
            draft.environment,
            yokai::gate_review::environment_fingerprint(&wizard.cfg).unwrap()
        );
        assert!(draft.smoke.is_none());
    }
}

#[derive(Default)]
pub(super) struct Snapshot {
    status: String,
    error: bool,
    failed: Option<JobKind>,
    logs: String,
    row: usize,
    scroll: u16,
}

pub(super) struct Trail {
    pub states: [State; 5],
    pub visited: [bool; 5],
    pub preview: Option<Step>,
    pub hits: Vec<(Rect, Step)>,
    saved: [Snapshot; 5],
}
impl Trail {
    pub fn new(cfg: &RunConfig, step: Step, method_missing: bool) -> Self {
        let runtime = yokai::settings::durable_path(&cfg.working_folder).is_file();
        let gate = !method_missing && yokai::gate_review::check(cfg).is_ok();
        let phases = !method_missing && yokai::assessment::check(cfg).is_ok();
        let state = |complete| {
            if complete {
                State::Complete
            } else {
                State::Pending
            }
        };
        let mut trail = Self {
            states: [
                state(runtime),
                state(gate),
                state(gate),
                state(phases),
                State::Pending,
            ],
            visited: [false; 5],
            preview: None,
            hits: vec![],
            saved: Default::default(),
        };
        trail.visited[step.index()] = true;
        if !runtime {
            trail.states[0] = State::Review;
        }
        trail
    }
}

impl Wizard {
    pub(super) fn displayed_step(&self) -> Step {
        self.trail.preview.unwrap_or(self.step)
    }

    pub(super) fn stash_view(&mut self) {
        self.trail.saved[self.step.index()] = Snapshot {
            status: std::mem::take(&mut self.status),
            error: self.error,
            failed: self.failed,
            logs: std::mem::take(&mut self.logs),
            row: self.row,
            scroll: self.scroll,
        };
    }

    pub(super) fn can_visit(&self, step: Step) -> bool {
        if !self.shown(step) {
            return false;
        }
        if self.method_issue.is_some() {
            return matches!(step, Step::Runtime | Step::Ready)
                && (step == Step::Runtime || self.trail.visited[step.index()]);
        }
        self.trail.visited[step.index()] || self.trail.states[step.index()] == State::Complete
    }

    pub(super) fn visit(&mut self, step: Step) -> Result<()> {
        if !self.can_visit(step) {
            return Ok(());
        }
        if self.pending.is_some() {
            if step == Step::Sensors && self.sensors.is_none() {
                self.sensors = Some(sensors::Draft::load(&self.cfg)?);
            }
            if step == Step::Assessment && self.assessment.is_none() {
                self.assessment = Some(assessment::Draft::load(&self.cfg)?);
            }
            self.trail.preview = (step != self.step).then_some(step);
            self.focus = 0;
            self.scroll = 0;
            return Ok(());
        }
        self.trail.preview = None;
        if step == self.step {
            return Ok(());
        }
        let previous = std::mem::take(&mut self.trail.saved[step.index()]);
        self.select(step)?;
        self.auto = false;
        self.status = previous.status;
        self.error = previous.error;
        self.failed = previous.failed;
        self.logs = previous.logs;
        self.row = previous.row;
        self.scroll = previous.scroll;
        self.choosing_style = false;
        self.editing_tier = None;
        self.reset_focus();
        Ok(())
    }

    pub(super) fn previous_step(&self) -> Option<Step> {
        Step::ALL
            .into_iter()
            .take(self.displayed_step().index())
            .rfind(|step| self.can_visit(*step))
    }

    pub(super) fn changed(&mut self, step: Step) {
        self.trail.states[step.index()] = State::Review;
        self.trail.states[Step::Ready.index()] = State::Pending;
        self.ready = false;
        self.start_requested = false;
        self.ready_evidence = None;
    }

    pub(super) fn complete_step(&mut self, step: Step) {
        self.trail.states[step.index()] = State::Complete;
    }

    pub(super) fn step_summary(&self, step: Step) -> String {
        match step {
            Step::Runtime if self.runtime.use_tiers => "Model tiers".into(),
            Step::Runtime => format!(
                "{} · {}",
                self.runtime.agent,
                if self.runtime.model.is_empty() {
                    "default"
                } else {
                    &self.runtime.model
                }
            ),
            Step::Sandbox => self.runtime.environment_label().into(),
            Step::Sensors => {
                let count = self
                    .sensors
                    .as_ref()
                    .map(|draft| draft.proposal.scripts.len())
                    .unwrap_or_else(|| {
                        yokai::sensors::discover(&self.cfg.sensors_dir())
                            .map_or(0, |scripts| scripts.len())
                    });
                format!("{count} {}", if count == 1 { "check" } else { "checks" })
            }
            Step::Assessment => {
                let count = self.assessment.as_ref().map_or_else(
                    || yokai::assessment::capture(&self.cfg).map_or(0, |scope| scope.len()),
                    |draft| draft.scope.len(),
                );
                format!("{count} {}", if count == 1 { "phase" } else { "phases" })
            }
            Step::Ready if self.ready => "Ready to start".into(),
            Step::Ready if self.method_issue.is_some() => "Continue with Junji".into(),
            Step::Ready => "Final review".into(),
        }
    }

    pub(super) fn draw_timeline(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.trail.hits.clear();
        let roomy = area.height >= 18 && area.width >= 18;
        let stride = if roomy { 3 } else { 2 };
        let steps = self.steps();
        for (position, step) in steps.iter().copied().enumerate() {
            let y = area.y + position as u16 * stride;
            if y >= area.bottom() {
                break;
            }
            let state = self.trail.states[step.index()];
            let selected = step == self.displayed_step();
            let (mark, color) = match state {
                State::Working => (
                    if self.reduced_motion {
                        "●"
                    } else {
                        ["◐", "◓", "◑", "◒"][self.pending.as_ref().map_or(0, |job| {
                            (job.started.elapsed().as_millis() / 250 % 4) as usize
                        })]
                    },
                    theme.turn,
                ),
                State::Complete => ("✓", theme.pass),
                State::Failed => ("!", theme.fail),
                State::Review => ("◆", theme.turn),
                State::Pending => ("○", theme.mute),
            };
            let label = match step {
                Step::Runtime => "Configuration",
                Step::Sandbox => "Environment",
                Step::Sensors => "Checks",
                Step::Assessment => "Phases",
                Step::Ready => "Review & start",
            };
            let line = Line::from(vec![
                Span::styled(
                    format!("{mark} {} ", position + 1),
                    Style::default().fg(color),
                ),
                Span::raw(if area.width >= 18 { label } else { "" }),
            ]);
            let hit =
                Rect::new(area.x, y, area.width, if roomy { 2 } else { 1 }).intersection(area);
            frame.render_widget(
                Paragraph::new(line).style(if selected {
                    yokai::tui::selected_row_style(theme, theme.agent)
                } else {
                    Style::default().fg(if self.can_visit(step) {
                        theme.agent
                    } else {
                        theme.mute
                    })
                }),
                Rect::new(hit.x, hit.y, hit.width, 1),
            );
            if self.can_visit(step) {
                self.trail.hits.push((hit, step));
            }
            if roomy && y + 1 < area.bottom() {
                let status = match state {
                    State::Working => "Working…".into(),
                    State::Review => "Needs approval".into(),
                    State::Failed => "Needs attention".into(),
                    State::Complete => self.step_summary(step),
                    State::Pending => "Pending".into(),
                };
                let status = compact_summary(&status, area.width.saturating_sub(2) as usize);
                frame.render_widget(
                    Paragraph::new(format!("│ {status}")).style(Style::default().fg(theme.mute)),
                    Rect::new(area.x, y + 1, area.width, 1),
                );
            }
            if step != Step::Ready && y + stride - 1 < area.bottom() {
                frame.render_widget(
                    Paragraph::new("│").style(Style::default().fg(theme.border)),
                    Rect::new(area.x, y + stride - 1, area.width, 1),
                );
            }
        }
        if area.width >= 18 && area.height > 16 {
            frame.render_widget(
                Paragraph::new(format!("1–{} or click to visit", steps.len()))
                    .style(Style::default().fg(theme.mute)),
                Rect::new(area.x, area.y + 16, area.width, 1),
            );
        }
    }

    pub(super) fn preview_text(&self) -> Vec<Line<'static>> {
        let step = self.displayed_step();
        let mut lines = vec![self.step_summary(step).into(), "".into()];
        match step {
            Step::Runtime => {
                for (index, band) in self.runtime.bands.iter().enumerate() {
                    if self.runtime.use_tiers {
                        lines.push(
                            format!(
                                "{}: {}",
                                ["Low", "Medium", "High", "Ultra"][index],
                                band.iter()
                                    .map(crate::init::format_candidate)
                                    .collect::<Vec<_>>()
                                    .join(" → ")
                            )
                            .into(),
                        );
                    }
                }
            }
            Step::Sandbox if self.cfg.sandbox.enabled => {
                lines.push(format!("Image: {}", self.cfg.sandbox.resolved_image()).into())
            }
            Step::Sensors => {
                if let Some(draft) = &self.sensors {
                    for (name, script) in &draft.proposal.scripts {
                        lines.push(name.clone().into());
                        lines.extend(
                            script
                                .content
                                .lines()
                                .map(|line| Line::from(line.to_owned())),
                        );
                    }
                }
            }
            Step::Assessment => {
                for (id, choice) in self
                    .assessment
                    .as_ref()
                    .map_or(&self.cfg.phases, |draft| &draft.choices)
                {
                    lines.push(
                        format!(
                            "{id}: {} · {}",
                            choice.tier.map_or("missing", |tier| tier.as_str()),
                            choice.reason.as_deref().unwrap_or("Reason needed")
                        )
                        .into(),
                    );
                }
            }
            _ => {}
        }
        lines
    }
}

fn compact_summary(text: &str, width: usize) -> String {
    if Line::raw(text).width() <= width {
        return text.into();
    }
    let mut text = text.to_owned();
    while Line::raw(&text).width() > width.saturating_sub(1) {
        text.pop();
    }
    text.push('…');
    text
}
