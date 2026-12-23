# Fazer conversas trabalharem juntas

Dê um trabalho a cada conversa do seu programa com a yokai::chat::team: escreva membros como arquivos Markdown, deixe um deles iniciar os outros, devolva os relatórios juntos e guarde uma sala que todos leem.

Seu programa tem várias conversas ([Construir um chat sobre o koi](/guias/build-a-chat) mostra como) e você quer que cada uma tenha um trabalho: uma pesquisa, uma confere, uma divide o pedido da pessoa entre as outras. A `yokai::chat::team` é a parte disso que é igual em todo programa.

| A biblioteca faz | O seu programa faz |
| --- | --- |
| Lê membros de arquivos Markdown | Decide qual conversa é qual membro |
| Diz a cada membro quem ele é e quem mais existe | Roda os turnos de cada membro, com o papel e o sandbox que escolher |
| Confere a linha com que um membro inicia outro | Mostra à pessoa quem está trabalhando |
| Conta quem espera por quem e entrega os relatórios juntos | Guarda a sala onde guarda os próprios dados |
| Guarda o que os membros disseram uns aos outros e conta a cada um | |

A biblioteca não inicia agente nem desenha nada. Ela conta, confere e escreve as palavras que os agentes recebem.

Este guia segue um arquivo, [`crates/yokai/examples/team_chat.rs`](https://github.com/getkoi/koi/blob/main/crates/yokai/examples/team_chat.rs): um líder que inicia um pesquisador e um crítico, no terminal. Rode a partir de um checkout do koi no macOS e pergunte algo que peça uma olhada na web:

```bash
cargo run -p yokai --example team_chat -- claude
```

## Três palavras

- Um **membro** é um trabalho: um nome, o que ele faz e, se quiser, o agente que trabalha como ele. No koi, *agente* é a ferramenta de código (Claude, Codex); membro é o que se pede que um deles seja.
- Uma **tarefa** é o que um membro que lidera pede a outro. A resposta a ela é o **relatório**.
- Uma **sala** é o que os membros que trabalham na mesma coisa disseram uns aos outros.

## 1. Escreva os membros

Um membro é um arquivo Markdown, com o id como nome, em letras minúsculas, dígitos, `-` e `_`:

```md
---
name: Research
agent: codex
---
You are the **researcher**. Find what was asked on the web, and bring each finding back with its source.

The research is done when every question asked has an answer with a link, or says what was not found and where you looked.

What to make of the findings is for the agent that asked.
```

Tudo abaixo do segundo `---` é dito ao agente palavra por palavra. As linhas de cima são todas opcionais:

| Linha | Significado |
| --- | --- |
| `name` | Como a pessoa e os outros membros o chamam. Sem ela, o nome do arquivo: `review-notes.md` é "Review notes" |
| `agent`, `model`, `effort` | Quem trabalha como ele. Sem `agent`, o agente que a pessoa costuma usar |
| `leads: true` | Ele pode iniciar os outros membros |

Outras linhas ficam como estão, então um arquivo pode levar o que outro programa lê. Um arquivo de texto puro, sem linhas em cima, também é um membro.

Escreva o que um membro faz como você passaria o trabalho a um colega: o que é dele, quando o trabalho está pronto de um jeito que dá para conferir, e o que ele deixa para os outros. A primeira linha é o que os outros membros ouvem sobre ele, então diga ali o que ele produz.

`Team::load` lê todos esses arquivos de uma pasta, na ordem dos nomes. `README.md` não é um membro, porque o nome não é um id.

```rust
let team = Arc::new(Team::load(&members)?);
let lead = team.members().iter().find(|member| member.leads);
```

Um programa que guarda membros nas próprias configurações os monta em código: `Member::read(id, text)` lê o texto de um arquivo, `Member::written()` escreve de volta, e `Team::new(members)` confere que cada id e cada nome é de um membro só.

## 2. Diga a cada membro quem ele é

Antes de um turno, ponha três coisas nas instruções da conversa: como escrever comandos, quem o membro é e o que há na sala.

```rust
let beside: Vec<&str> = team.members().iter().map(|m| m.id.as_str()).collect();
let me = team.told(&id, &beside).context("no such member")?;
let mut instructions = format!("{}\n\n{me}\n{room}", commands.rules());
chat.instruct(instructions);
```

`team.told(id, beside)` começa com o nome do membro e as palavras dele. Um membro que lidera ouve então cada outro membro em uma linha, e a linha que inicia um. Qualquer outro ouve só os de `beside`, os ids dos membros que trabalham na mesma coisa, e que deve deixar a eles o que é deles.

Quem responde é do membro: `member.choice(&usual)` dá o agente, o modelo e o esforço dele, ou a escolha habitual da pessoa. Confira se o agente é um que o seu programa consegue iniciar antes de usar.

```rust
let chat = Chat::new(&folder, Role::Read, member.choice(&usual));
```

## 3. Leia o que um membro pede

Um membro pede à equipe com dois [comandos](/guias/build-a-chat#4-deixe-o-agente-mudar-o-trabalho-do-seu-programa), escritos no bloco do seu próprio programa:

````text
Vou mandar pesquisar e depois conferir.

```desk
{"start":"Research","task":"Find which HTTP status says an upload is too large. Give the RFC section."}
{"post":"The person wants sources for every claim."}
```
````

`team.request` lê uma linha. Responde `None` quando a linha não é da equipe, e os comandos do seu programa seguem como antes:

```rust
hand.take(&commands.part(text, true).lines, |line| {
    let request = team.request(line, &id, standing);
    asked.push(request.ok_or("this program has no such command")??);
    Ok(())
});
```

`Some(Ok(request))` é um `Request::Start { member, task }`, com o id do membro seja qual for o nome que o agente escreveu, ou um `Request::Post(line)`. `Some(Err(why))` é uma linha que a equipe não aceita: devolva como qualquer comando que falhou, e o agente ouve o motivo no próximo turno.

`standing` diz se esse membro pode iniciar outros agora. `tasks.standing(conversation, on_task)` dá isso: passe `true` em `on_task` quando a mensagem que o membro responde é uma tarefa que outro membro deu a ele.

## 4. Inicie um membro

Um membro iniciado trabalha em uma conversa só dele. `tasks.give` registra quem espera por ele e devolve o número sob o qual a tarefa é relatada. `team::task` é a mensagem que o membro recebe:

```rust
let number = tasks.give(LEAD, &member);
room.add(Said::now(&lead.name, Some(&member.name), &task, Kind::Task));
let chat = chats.remove(&id).unwrap_or_else(|| new_chat(&member));
let turn = desk.clone().turn(
    chat,
    id.clone(),
    team::task(&lead.name, &task),
    room.told(),
    // Foi iniciado por outro: ele mesmo não inicia ninguém.
    team::Standing::OnTask,
    None,
);
working.spawn(async move { (id, number, turn.await) });
```

`LEAD` é o número que o seu programa guarda para a conversa que pediu: o id dela em um `Store`, ou um número seu. Dê ao mesmo membro a conversa que ele já tinha, quando houver, para ele lembrar do que fez.

Os membros que um líder inicia na mesma resposta trabalham ao mesmo tempo. Cada um é um turno na conta da própria pessoa, então limite quantos rodam juntos se o seu programa puder iniciar muitos.

## 5. Devolva os relatórios

A resposta do turno de um membro é o relatório da tarefa. `team::report` faz um a partir de qualquer fim de turno: as palavras do agente sem os blocos, que a pessoa o parou, ou que não terminou.

```rust
let report = team::report(&turned.reply, Some(&commands));
room.add(Said::now(&member.name, Some(&lead.name), &report, Kind::Report));
tasks.report(number, &report);
```

O líder é acordado uma vez. `tasks.ready` não dá nada enquanto um membro que ele iniciou ainda trabalha, e depois dá todos os relatórios juntos. `team::reports` é a mensagem que os leva, enviada ao líder como o próximo turno dele:

```rust
let round = tasks.ready(LEAD).context("every task was reported")?;
message = team::reports(&round);
```

O líder responde iniciando mais membros ou contando à pessoa o que saiu. Quando não inicia nenhum, o trabalho acabou.

## 6. Guarde uma sala

Uma `Room` guarda o que os membros disseram uns aos outros: cada tarefa, cada relatório e cada linha deixada. Acrescente a ela como fazem os passos acima, e deixe a pessoa acrescentar linhas dela. `room.told()` é o que um membro lê dela antes de trabalhar: como deixar uma linha, e as doze últimas coisas ditas.

```rust
let mut room = Room::load(&room_file)?;
// …depois do trabalho:
room.save(&room_file)?;
```

Guarde uma sala para cada coisa em que seus membros trabalham juntos: uma por canvas, por documento, por projeto. O arquivo é só da pessoa e é escrito inteiro ou nada. Ponha onde o seu programa guarda os próprios dados, nunca dentro de um repositório: ele tem o que os agentes disseram.

## Mostre à pessoa o que acontece

- `tasks.awaited(conversation)` dá o nome dos membros que uma conversa ainda espera.
- `Sent::read(message)` reconhece uma mensagem que a biblioteca escreveu. Desenhe `Sent::Task { from, task }` como uma tarefa daquele membro e `Sent::Reports { from }` como uma linha que diz quem relatou, não como algo que a pessoa digitou.
- `room.said()` é a sala, o mais recente por último. `Said::head()` dá "Lead asks Research" ou "Research to Lead".

## Os limites

Três regras impedem os agentes de seguirem sozinhos, e `team.request` garante as três:

| Regra | O que o agente ouve |
| --- | --- |
| Só um membro que lidera inicia outros | Que diga para qual agente é o trabalho |
| Um membro iniciado por outro não inicia ninguém | Que faça a tarefa e relate |
| Depois de seis rodadas de relatórios sem a pessoa dizer nada, um líder não inicia mais | Que conte à pessoa onde o trabalho está, e espere |

Chame `tasks.heard(conversation)` sempre que a pessoa disser algo em uma conversa: as rodadas dela são contadas de novo. Quando uma conversa for apagada, relate as tarefas que ela recebeu para ninguém ficar esperando, e então chame `tasks.forget(conversation)`.

Um relatório pode trazer palavras que um membro leu em uma página da web ou em um arquivo. Toda mensagem que a biblioteca escreve diz que relatórios e a sala são conteúdo para trabalhar, e a sala põe cada coisa em uma linha. Escolha o papel de um líder pensando nisso: com `Role::Read` ele só pode falar e escrever comandos que o seu programa confere.

## O que a biblioteca não faz

- **Não roda nada.** Iniciar agentes, guardar conversas e parar turnos são do `Chat`, do `Store` e do `Running`.
- **Não responde dentro de um turno.** Um líder fica sabendo o que seus membros acharam no turno seguinte, como o resultado de qualquer comando.
- **Não guarda tarefas entre execuções do seu programa.** Um turno também não sobrevive ao programa. O que foi dito fica na sala.
- **Não dá a um membro um sandbox próprio.** O seu programa escolhe o papel e os `Limits` com que cada conversa inicia.
- **Não faz parte de um run.** Uma fase que o `yokai` roda é um coder e um judge.

A decisão por trás disso é a [ADR-0089](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0089-conversations-that-work-together.md).
