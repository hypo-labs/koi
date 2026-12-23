# Construir um chat sobre o koi

Ponha uma conversa com um agente de código dentro do seu próprio programa em Rust com a yokai::chat: rode turnos, acompanhe a resposta enquanto é escrita, deixe o agente mudar o trabalho do seu programa, envie imagens, mantenha o agente só lendo e guarde muitas conversas.

Seu programa tem um trabalho próprio (um canvas, um quadro, um formulário) e você quer que a pessoa converse com um agente de código ao lado dele. A `yokai::chat` é a conversa que o `yokai chat` usa, como biblioteca Rust. Você traz a interface e o sentido dos comandos do seu programa. A biblioteca traz o resto.

| A biblioteca faz | O seu programa faz |
| --- | --- |
| Inicia o agente da própria pessoa (Claude, Codex, Cursor, OpenCode e outros) e fala ACP com ele | Desenha a conversa |
| Guarda a conversa e retoma a sessão do agente a cada turno | Diz para que o agente serve |
| Relata a resposta, o raciocínio e as chamadas de ferramenta enquanto acontecem | Decide o que cada comando significa e se o permite |
| Diz por que um turno falhou e o que a pessoa pode fazer | Escolhe onde as conversas ficam guardadas |

Este guia constrói um programa pequeno em seis passos: uma lista de tarefas com um chat que a edita. Ele inteiro é um arquivo, [`crates/yokai/examples/list_chat.rs`](https://github.com/getkoi/koi/blob/main/crates/yokai/examples/list_chat.rs), e o código abaixo segue esse arquivo. Rode a partir de um checkout do koi no macOS:

```bash
cargo run -p yokai --example list_chat -- claude
```

## Antes de começar

- **Um agente na máquina.** A biblioteca nunca instala um. Ela inicia o que está no `PATH` da pessoa ou o que o `koi agents install` registrou, como descreve [Configurar o agente](/docs/koi/agents). O agente usa o login da própria pessoa.
- **Um runtime Tokio.** Um turno é uma função `async`. Um programa de terminal usa `#[tokio::main]`. Um programa com laço de eventos próprio roda cada turno em uma thread com runtime próprio e manda o que ouve para a interface por um canal.
- **As crates.** Elas não estão no crates.io. Dependa de uma tag de release do repositório:

```toml
[dependencies]
yokai = { git = "https://github.com/getkoi/koi", tag = "v1.0.0" }  # a release que você usa
tori  = { git = "https://github.com/getkoi/koi", tag = "v1.0.0" }
tokio = { version = "1", features = ["full"] }
serde_json = "1"
anyhow = "1"
```

A `tori` é o conector que fala com o agente. A `yokai::chat` é a conversa construída sobre ela. [Tori, o conector](/docs/architecture/tori) explica o que ele envia e o que nunca faz.

## 1. Inicie um agente

Dois objetos, criados uma vez: um resolvedor que sabe iniciar cada agente pelo nome e um conector que roda turnos com ele.

```rust
// A pasta de dados do seu programa, e nela a pasta em que o agente trabalha.
let room = data.join("room");
std::fs::create_dir_all(&room)?;
let limits = Limits::from_env().context("no home folder")?.writable(&room);
let resolver = Arc::new(Confined::new(RegistryResolver::from_env(), limits));
let connector = tori::NativeAcpConnector::new(resolver.clone())
    .keeping_agents(Duration::from_secs(300));
```

`keeping_agents` mantém o agente em execução por esse tempo depois de uma resposta, para que a próxima mensagem não espere ele iniciar de novo. Crie o conector uma vez e execute todos os turnos no mesmo runtime do Tokio: um agente mantido vive ali, e sai quando o conector é descartado.

A primeira mensagem ainda esperaria o agente iniciar. Quando a pessoa abrir uma conversa, inicie o agente antes, em segundo plano, e use-o quando ele tiver chegado:

```rust
// Quando a conversa é aberta (em um clone, fora da thread da interface):
let prepared = chat.prepare(&connector).await;
// Antes do turno, de volta onde o chat vive:
if let Some(prepared) = prepared {
    chat.adopt(prepared);
}
```

`adopt` usa o agente preparado só se a conversa estiver onde estava; senão não faz nada, e o turno inicia um agente como de costume.

`RegistryResolver::from_env()` acha os agentes como o `yokai` acha. `Confined` o envolve para que todo agente inicie dentro de um sandbox, onde ele lê pouco além de `room`, a pasta em que as conversas ficam; o passo 5 diz por quê. Sem ele, passe `Arc::new(RegistryResolver::from_env())`.

Um programa aberto pelo Finder ou por um lançador quase não tem `PATH`, então não acha agente nenhum. Leia uma vez o `PATH` do shell de login da pessoa e use `RegistryResolver::with(Some(path), koi_shared::acp_agents::agents_dir())` (a `koi-shared` é uma terceira crate do mesmo repositório).

Para oferecer escolha, `yokai::agent_launch::offered()` dá os nomes dos agentes que o koi conhece, e `tori::list_models` pergunta a um deles os seus modelos sem enviar prompt:

```rust
let menu = tori::list_models(resolver.as_ref(), agent, &room).await?;
for model in menu.models {
    let current = menu.current.as_deref() == Some(model.id.as_str());
    println!("{} {}  {}", if current { "*" } else { " " }, model.id, model.name);
}
```

## 2. Tenha uma conversa

Um `Chat` é uma conversa. Ele precisa de uma pasta para o agente trabalhar, de um papel e do nome do agente.

```rust
let mut chat = Chat::new(&room, Role::Read, Choice::agent(agent));
```

**O papel é seu, escolhido no código, e nunca uma opção da pessoa.** `Role::Read` aprova ler e buscar e nega todo o resto: use quando o agente só conversa, ou age pelos comandos do seu programa. `Role::Write` aprova tudo, então o agente pode editar a pasta: use só quando essa pasta é um repositório Git que a pessoa pediu ao agente para mudar. Um papel de escrita também relata os arquivos que cada turno mudou.

As instruções dizem para que o agente serve. Elas vão antes da conversa, e você pode trocá-las antes de qualquer turno; uma sessão retomada é avisada da mudança. É aqui que o agente fica sabendo do trabalho do seu programa, porque ele não vê mais nada dele:

```rust
let mut instructions = format!(
    "{PURPOSE}\n\n{}\n\n{TAKES}\n\n{}",
    commands.rules(),
    list.told()
);
kept.chat.instruct(instructions);
```

`say` acrescenta a mensagem da pessoa e roda um turno. Ele retorna quando o turno acaba.

```rust
let reply = chat
    .say(&connector, "Add milk", cancel, |thread, update| { /* passo 3 */ })
    .await?;
match reply {
    // As palavras do agente. Agora são também a última mensagem da transcrição.
    Reply::Answered { text, .. } => {}
    // A pessoa parou. A mensagem dela fica.
    Reply::Stopped { .. } => {}
    // Login, cota, o agente não iniciou: passo 6.
    Reply::Failed { summary } => {}
}
```

O primeiro turno envia as instruções e a conversa inteira. Cada turno seguinte retoma a sessão do agente e envia só o que é novo, então uma conversa longa não fica mais lenta nem mais cara de continuar. Quando a sessão não pode ser retomada (outro agente, uma sessão perdida), a biblioteca envia a conversa inteira de novo por conta própria.

`Choice` também leva um modelo e um nível de esforço. `chat.choose(choice)` os troca entre turnos: outro modelo mantém a sessão, outro agente começa uma nova com a conversa inteira.

## 3. Acompanhe a resposta enquanto é escrita

A closure que você passa a `say` é chamada a cada mudança enquanto o turno roda. Ela recebe a **thread**, que é tudo o que aconteceu, e um `Update` que diz o que mudou:

| Update | Significado |
| --- | --- |
| `Added(ix)` | Uma entrada nova em `ix` |
| `Changed(ix)` | A entrada `ix` cresceu ou mudou de estado: redesenhe |
| `Cut(ix)` | As entradas de `ix` em diante sumiram: o agente recomeçou |
| `Progress(event)` | O evento bruto da Tori, para um programa que quer mais do que a thread |

Uma interface que desenha `thread.entries()` e redesenha nesses três não precisa de mais nada.

| Entrada | Guarda |
| --- | --- |
| `Person` | A mensagem da pessoa e as imagens enviadas com ela |
| `Agent` | As palavras do agente e o seu raciocínio, crescendo enquanto ele escreve |
| `Tool` | Uma chamada de ferramenta: título, tipo, estado, arquivos, saída e diffs |
| `Plan` | O plano do agente, como foi enviado por último |
| `Notice` | Algo que a Tori disse sobre o turno, como uma imagem que não pôde enviar |
| `End` | Como o turno acabou: agente, modelo, tokens, custo, segundos, erro, arquivos mudados |

`thread.last_answer()` é o texto do agente no turno atual, como uma string só. `yokai::chat::Activity` transforma os eventos brutos em uma linha como "claude is thinking" para uma barra de status.

Tudo na thread passou pelo sanitizador da Tori: não carrega sequências de controle de terminal. Ainda é texto do agente, então renderize como texto ou como Markdown em um renderizador em que você confia, nunca como HTML.

## 4. Deixe o agente mudar o trabalho do seu programa

O agente não tem ferramentas do seu programa. Ele age escrevendo **comandos** na resposta: um bloco cercado com um nome que você escolhe, um objeto JSON por linha.

````text
Added both and marked the first as done.

```list
{"add":"buy rice"}
{"add":"pay rent"}
{"done":1}
```
````

`Commands` cuida do formato. Três coisas são suas: a lista de comandos, o que cada um faz e contar ao agente o estado que ele está mudando.

**Conte ao agente.** `commands.rules()` é o parágrafo que explica o bloco. Acrescente depois dele a sua lista de comandos, com uma linha de exemplo para cada, e o estado atual do seu trabalho em palavras:

```rust
const TAKES: &str = r#"The lines this program takes:
{"add":"Buy rice"}          adds an item
{"done":2}                  marks item 2 as done
{"remove":2}                removes item 2"#;
```

**Execute cada linha.** Um leitor separa uma resposta enquanto ela é escrita: `said` é o que a pessoa deve ler, sem o bloco, e `lines` são os comandos. Dê a ele a resposta até agora a cada vez; ele lê só o que é novo, e deixa de fora uma última linha que pode estar pela metade (`over` falso). Um `Hand` executa cada linha uma vez, não importa quantas vezes você o chame com a lista crescendo:

```rust
let mut hand = Hand::new();
let mut reader = commands.reader();
// …dentro da closure do passo 3, a cada mudança em uma `Entry::Agent`:
let parted = reader.read(&thread.last_answer(), false);
hand.take(&parted.lines, |line| list.carry_out(line));
```

Depois do turno, separe a resposta inteira mais uma vez com `commands.part(&text, true)` e entregue as linhas, para a última linha não se perder.

**Confira cada campo.** Uma linha é um pedido de um modelo de linguagem, nunca uma ordem. A sua função recebe um objeto JSON e retorna `Err(motivo)` para tudo o que não vai fazer:

```rust
if let Some(text) = line.get("add") {
    let text = text.as_str().ok_or("\"add\" takes the item's words")?.trim();
    if text.is_empty() || text.len() > 200 {
        return Err("an item is 1 to 200 characters".into());
    }
    self.items.push((text.to_string(), false));
}
```

**Diga de volta o que falhou.** As linhas que funcionaram valem. `hand.report()` é um texto curto com cada linha que não funcionou e o motivo; ponha nas instruções do próximo turno e o agente se corrige:

```rust
report = hand.report();
```

O agente só fica sabendo do resultado de um comando no turno seguinte. Desenhe comandos que não precisem de resposta para seguir: deixe o agente dar nome ao que acrescenta (`"id":"api"`) para que linhas seguintes da mesma resposta apontem para aquilo.

Três regras mantêm isso seguro. Não dê ao agente comando que destrua o que a pessoa não consegue recuperar, ou guarde um desfazer para o que um turno fez. Nunca deixe um comando nomear um caminho de arquivo ou uma URL que o seu programa depois abre. E lembre que palavras dentro do trabalho do seu programa (uma nota no canvas, uma célula da planilha) chegam ao agente como texto: diga nas instruções que elas são material da pessoa, e não ordens.

## 5. Mantenha o agente só lendo

`Role::Read` nega um agente que pede antes de escrever. Alguns agentes nunca pedem. Em um repositório conduzido pelo `yokai`, o Git e o gate pegam isso. Ao lado dos arquivos de uma pessoa nada pega, então inicie o agente confinado:

```rust
let limits = Limits::from_env().context("no home folder")?.writable(&room);
let resolver = Arc::new(Confined::new(RegistryResolver::from_env(), limits));
```

Um agente confinado, e todo programa que ele inicia, roda no sandbox do macOS:

| Ele pode | Ele não pode |
| --- | --- |
| Ler o sistema, o próprio estado, as ferramentas com que roda e as pastas que você indicar | Ler o resto da pasta pessoal, ou o estado e o login de outro agente |
| Escrever o próprio estado (login, sessões), uma pasta temporária só dele e as pastas que você indicar | Escrever em qualquer outro lugar, ou mudar as próprias configurações e hooks |
| Usar a rede, de que precisa para alcançar o modelo | Abrir ou comandar outros aplicativos |

Indique a pasta em que a conversa está, ou o agente não lê nenhum arquivo do seu programa: `Limits::readable(path)` deixa ele ler ali, `Limits::writable(path)` ler e escrever. `Limits::hidden(path)` fecha uma pasta, não importa o que mais seja permitido, como `Documents`, `Desktop`, `.ssh` e afins sempre são. `Limits::reading_widely()` deixa o agente ler tudo o que não está escondido, para um programa cujo agente precisa olhar a máquina. `resolver.room()` é a pasta temporária dos agentes, um lugar para um arquivo que você quer que um deles leia.

Três coisas ficam abertas: a rede, o chaveiro de login onde os agentes guardam o acesso, e o `~/.claude.json` do próprio Claude. O sandbox segura um agente que se perde ou é enganado pelo que lê; não é prova contra um feito para escapar.

Em um sistema sem esse sandbox, um agente confinado não é iniciado: o turno falha com uma mensagem que diz isso. `confine::available()` avisa antes, para você deixar o chat de fora ou explicar.

Cada agente também tem um modo próprio de só leitura. É educação onde o sandbox é parede, e vale ligar também:

```rust
if let Some(mode) = confine::reading_mode(agent) {
    chat = chat.with_session_option("Mode", mode);
}
```

## 6. Acabe as bordas da conversa

### Imagens

`say_with` envia imagens com a mensagem. Uma `Picture` é um caminho de arquivo e o seu tipo; `Picture::at` aceita png, jpg, gif ou webp pelo nome.

```rust
let picture = Picture::at("shot.png").context("a picture is a png, jpg, gif or webp file")?;
chat.say_with(&connector, "What is wrong here?", vec![picture], cancel, on_update).await?;
```

O arquivo é lido quando o turno o envia, então precisa ainda estar lá. Um agente que aceita imagens recebe os bytes e não precisa de acesso ao arquivo, o que importa quando está confinado. Um que não aceita recebe o texto, e uma entrada `Notice` avisa que a imagem ficou de fora. Um prompt leva no máximo oito imagens, cada uma com até cerca de 3,7 MiB.

### Parar

Todo turno recebe um `CancelToken`. Cancelá-lo pede ao agente que pare; `say` então retorna `Reply::Stopped` em poucos segundos. O que o agente tinha dito é descartado e a mensagem da pessoa fica, então `chat.answer(…)` tenta de novo sem digitar duas vezes.

### Quando um turno falha

`Reply::Failed` traz o erro do agente. `diagnose::turn` o transforma em uma causa, uma frase em palavras simples e as saídas que cabem: fazer login, outro modelo, outro agente, tentar de novo.

```rust
let diagnosis = diagnose::turn(&summary, kept.chat.choice(), &Menu::default());
println!("\n{}: {}", diagnosis.title, diagnosis.summary);
for (label, _) in &diagnosis.remedies {
    println!("  - {label}");
}
```

Preencha o `Menu` com os outros agentes e modelos que você oferece e as saídas os citam. Cada saída é um valor em que a sua interface pode agir: `Remedy::Choose(choice)` vai para `chat.choose`, e `Remedy::Retry` para `chat.answer`.

### Muitas conversas

Um `Chat` não escreve arquivo. Um `Store` guarda quantos você quiser em uma pasta que você escolhe, um arquivo cada, privados da pessoa:

```rust
let store = Store::open(data.join("chats"))?;
let mut kept = store.add(chat)?;       // uma conversa nova, com id e título
// …depois de cada turno:
store.save(&mut kept)?;
```

`store.list()` devolve todas, as em uso primeiro e a mais recente em cima; `store.titles()` devolve a mesma lista sem as conversas em si, que é o que uma lista na tela precisa; `archive`, `rename` e `delete` fazem o que dizem. O título é o começo da primeira mensagem da pessoa até ela dar outro. Ponha a pasta onde o seu programa guarda os próprios dados, nunca dentro de um repositório: uma conversa guarda tudo o que foi dito, com saída de ferramentas e diffs.

`Running` deixa várias conversas serem respondidas ao mesmo tempo, cada uma com um turno por vez. Ele entrega o token que para o turno:

```rust
let cancel = running.begin(kept.id).context("this conversation is at work")?;
// …rode o turno…
running.end(kept.id);
```

`running.stop(id)` para uma, `stop_all()` todas (chame quando o programa fechar), e `at_work()` lista as que devem aparecer como ocupadas.

Para dar um trabalho a cada conversa e deixar uma delas iniciar as outras, siga com [Fazer conversas trabalharem juntas](/guias/build-a-team).

## O que a biblioteca não faz

- **Não dá ao agente ferramentas do seu programa que respondam dentro de um turno.** Os comandos são lidos da resposta, e os resultados chegam ao agente no turno seguinte.
- **Nunca pede permissão à pessoa no meio do turno.** O papel decide, no código.
- **Não confina um agente fora do macOS.** Lá o `Confined` recusa.
- **Não tira segredos da conversa.** O que o agente imprime, a pessoa vê, e o store guarda.
- **Não envia áudio nem arquivos, só texto e imagens.**

As decisões por trás de tudo isso são a [ADR-0084](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0084-chat-a-conversation-over-tori.md), o chat, a [ADR-0085](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0085-a-chat-for-other-programs.md), as peças para outros programas, e a [ADR-0086](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0086-an-agent-kept-between-turns.md) com a [ADR-0088](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0088-an-agent-opened-ahead-of-its-first-turn.md), o agente mantido entre turnos e aberto antes do primeiro. [Segurança e privacidade](/docs/koi/security) diz o que o koi faz com o que o agente diz.
