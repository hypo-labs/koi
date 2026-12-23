# Comandos

Cada subcomando e flag do yokai, as variáveis de ambiente que ele lê e como cada agente compatível faz login.

## Sinopse

```bash
yokai [OPTIONS]                       # prepara se preciso e executa fases
yokai setup [OPTIONS]                 # abre o assistente de preparação
yokai doctor [--probe]                # verificações somente leitura
yokai turn <agent> [prompt]           # um turno de agente fora de uma execução
yokai turn --list [agent]             # os agentes, ou os modelos de um agente
yokai chat <agent> [mensagem]         # uma conversa com um agente
yokai migrate [--prefer legacy|new]   # converte configurações da CLI do Koi
yokai guidance sensors|assess|sandbox|turn|steer # mostra as regras da skill auxiliar
```

| Subcomando | Observações |
| --- | --- |
| `setup` | Precisa de um terminal interativo no host e de um repositório Git. Veja [Preparar um projeto](/docs/yokai/preparation) |
| `doctor` | Confere as ferramentas, os arquivos da execução, a revisão do gate, a skill do Junji e qual `yokai` Linux uma execução em sandbox vai usar. Também inicia o adaptador de cada agente configurado só para o handshake do ACP, sem sessão, sem prompt e sem custo |
| `doctor --probe` | Também roda um turno mínimo por agente para confirmar o login. Um erro de login mostra como entrar |
| `guidance` | Não precisa de projeto |

Não existem os subcomandos `configure`, `sensors` nem `assess`. A preparação acontece no assistente ou pela skill auxiliar `/yokai`.

Quando o handshake falha, o `doctor` diz se o adaptador não está instalado, caiu ao iniciar, fala outro protocolo ou estourou o tempo. O `koi doctor` lista cada agente e a versão de cada skill.

## Opções

Todas as opções funcionam com o `yokai` sem argumentos e com o `setup`. O `turn` usa só `--repo`, `--model` e `--effort`.

| Flag | Substitui | Padrão e observações |
| --- | --- | --- |
| `--working-folder <path>` | nada | `.koi/run` |
| `--repo <path>` | nada | `.` |
| `--agent <name>` | listas de tiers | Fixa nesta execução: `claude`, `codex`, `cursor`, `opencode`, `antigravity` ou outro id do registry ACP |
| `--model <id>` | listas de tiers | Fixa nesta execução. ID opaco |
| `--effort <level>` | listas de tiers | Fixa nesta execução. Nível opaco |
| `--max-iters <n>` | `build.max_iters` | `3` quando não definido em lugar nenhum |
| `--token-savings` | `token_savings` | Duas sessões por fase, com revisão obrigatória |
| `--no-token-savings` | `token_savings` | Desliga um `true` salvo |
| `--allow-gated` | nada | Autoriza fases com aprovação nesta execução. As diretrizes permanentes continuam valendo |
| `--guarded` | nada | Para em cada fase com aprovação. Isso já é o padrão. A flag continua por causa de scripts antigos |
| `--once` | nada | Executa uma fase e sai |
| `--headless` | nada | Texto simples. Também liga quando a saída não é um terminal |
| `--json` | nada | Um objeto JSON por linha no stdout, terminando com o [registro de resultado](#registro-de-resultado). Implica `--headless` |
| `--max-cost <usd>` | nada | Para antes de um turno quando a execução já gastou esse valor |
| `--max-tokens <n>` | nada | O mesmo, em tokens, para agentes que não informam custo |
| `--theme <name>` | `YOKAI_THEME` | `terminal`, `yoru`, `hiru` (`yoi` e `asa` são apelidos de `yoru`) |
| `--host` | `sandbox.enabled` | Roda no host nesta execução |
| `--detail` | nada | Mantida por compatibilidade. O setup sempre termina com uma revisão |

A flag `--permission` foi removida, e o Yokai a recusa como opção desconhecida. O agente sempre age sem pedir confirmação.

| Código de saída | Significado |
| --- | --- |
| `0` | A execução avançou ou terminou |
| `2` | Uma parada, no modo headless |
| `141` | O leitor do stdout saiu, e a execução foi parada |
| Outro valor diferente de zero | Um erro na verificação inicial |

## Registro de resultado

Com `--json`, cada linha do stdout é um objeto JSON. A execução é a mesma do `--headless`, e só o formato do stdout muda. O stderr e os códigos de saída continuam iguais.

As linhas de progresso têm a forma `{"type":"text","text":"…"}` e trazem o mesmo texto do `--headless`. Um objeto pode ter parte de uma linha ou várias linhas.

A última linha é o registro de resultado:

```json
{"type":"result","outcome":"halt","code":"recovery-exhausted","phase":"P3","reason":"recovery did not resolve P3 after 3 cycle(s)"}
```

| Campo | Valor |
| --- | --- |
| `outcome` | `complete` (não sobrou fase pronta), `advanced` (o `--once` avançou uma fase) ou `halt` |
| `code` | O código da parada, só em uma parada |
| `phase` | A fase em andamento, quando havia uma |
| `reason` | A frase para uma pessoa ler, só em uma parada. O texto pode mudar. O código não muda |

Uma execução que não conseguiu começar não imprime registro, então sem registro nenhuma fase rodou. O `yokai turn` ignora o `--json`.

### Códigos de parada

| Código da parada | A execução parou porque |
| --- | --- |
| `gated` | A próxima fase tem aprovação e a execução não tinha `--allow-gated` |
| `board-action` | A próxima ação do quadro não é `/junji next` |
| `gate-review-required` | Os sensores faltam, ou a revisão não corresponde a eles |
| `assessment-required` | Uma fase está sem tier ou sem motivo |
| `budget` | O teto de `--max-cost` ou `--max-tokens` foi atingido |
| `stall` | Uma fase não avançou em duas execuções |
| `contract-miss` | O cartão, o commit, o gate ou a árvore falhou, e a recuperação não resolveu |
| `not-converged` | A recuperação está desligada e o Build gastou as iterações |
| `recovery-exhausted` | A recuperação gastou `recovery_cycles` em uma fase |
| `login-required` | O agente pediu login |
| `refusal` | O agente recusou, e o substituto também |
| `turn-failed` | Um turno do agente falhou ou estourou o tempo |
| `aborted` | O turno foi cancelado |

Um código publicado mantém o significado. Códigos novos podem aparecer, então trate um código desconhecido como "pergunte a uma pessoa".

[Problemas na execução](/docs/yokai/troubleshooting#códigos-de-parada) mostra o que conferir em cada código, e [Conduzir com um agente](/docs/yokai/steer) mostra o que um agente faz.

## Um turno fora de uma execução

`yokai turn <agent> [prompt]` envia um prompt a um agente em uma sessão nova e mostra o que ele faz. [Delegar a outro agente](/guias/another-agent) mostra como usar.

| Forma ou flag | O que faz |
| --- | --- |
| `<agent>` | Um nome verificado ou um id do registry instalado (`koi agents list`). `--agent` não é aceito |
| `[prompt]` | O prompt. Sem ele, ou com `-`, o prompt vem do stdin |
| `--list` | Mostra os agentes e se cada um está instalado. Não inicia nenhum agente |
| `--list <agent>` | Inicia esse agente, não envia prompt e mostra os modelos dele, com o padrão marcado com `*` |
| `--wait-for <arquivo>` | Mantém o agente aberto depois do turno até o arquivo existir. O arquivo precisa ser novo ou ter mudado, e não pode estar vazio. O stderr avisa uma vez que está esperando |
| `--wait-timeout <segundos>` | Limita a espera do `--wait-for` a partir do fim do turno. Padrão `300` |
| `--repo`, `--model`, `--effort` | As únicas opções globais que valem |

Ele roda sempre no host. O stdout usa as mesmas linhas do `--headless`, e o stderr recebe uma linha de fechamento.

| Código de saída | Significado |
| --- | --- |
| `0` | O agente encerrou o turno |
| `1` | O turno falhou: agente não instalado, sem login, caiu ou estourou o tempo |
| `2` | O agente parou antes (limite de tokens ou de requisições, recusa), ou o arquivo do `--wait-for` não apareceu. O trabalho pode estar parcial |
| `141` | O leitor do stdout saiu. O turno foi cancelado |

## Uma conversa com um agente

`yokai chat <agent> [mensagem]` abre uma conversa: cada linha é uma mensagem, e a sessão do agente é retomada a cada turno, então ele recebe só o que é novo. Como no `yokai turn`, o agente age sem perguntar e pode editar o repositório. Cada turno termina com a mesma linha de fechamento do `yokai turn` e com os arquivos que ele mudou.

| Linha | O que faz |
| --- | --- |
| `/agent <nome>` | Continua com outro agente. Ele recebe a conversa inteira |
| `/model <id\|default>` | Continua com outro modelo do mesmo agente, na mesma sessão |
| `/effort <nível\|default>` | Muda o esforço |
| `/retry` | Responde de novo a última mensagem |
| `/new` | Começa outra conversa |
| `/exit` | Encerra (também Ctrl-D, ou o fim do stdin) |
| Outra linha com `/` | Vai para o agente, como os comandos dele |
| Linha terminada em `\` | Continua na linha seguinte |

Ctrl-C para o turno, e a mensagem fica para o `/retry`. Quando um turno falha, o chat diz por quê e mostra o comando de cada saída (outro modelo, outro agente, tentar de novo). `--repo`, `--model` e `--effort` valem. A biblioteca por trás é a `yokai::chat` ([ADR-0084](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0084-chat-a-conversation-over-tori.md)). Outro programa pode construir o próprio chat sobre ela, com imagens, comandos para o programa, um papel de leitura em sandbox e um lugar para guardar muitas conversas: [Construir um chat sobre o koi](/guias/build-a-chat) ([ADR-0085](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0085-a-chat-for-other-programs.md)). Um programa com várias conversas pode dar um trabalho a cada uma e deixar uma iniciar as outras: [Fazer conversas trabalharem juntas](/guias/build-a-team) ([ADR-0089](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0089-conversations-that-work-together.md)).

## Variáveis de ambiente

| Variável | Para que serve |
| --- | --- |
| `YOKAI_THEME` | O tema inicial do cockpit |
| `YOKAI_REDUCED_MOTION` | `1` deixa a animação do setup parada |
| `YOKAI_SANDBOX_INNER` | Definida no supervisor dentro da sandbox. Impede que esse processo abra outra sandbox ou o setup |
| `YOKAI_LINUX_BINARY` | O caminho de um `yokai` Linux para a sandbox. Vence as cópias em cache e baixadas |
| `KOI_DATA_DIR` | Onde o lançador da sandbox guarda os binários Linux. O padrão é `~/.local/share/koi` |
| `KOI_AGENTS_DIR` | Onde o `koi agents install` põe os agentes e onde o Yokai os procura. O padrão é `$XDG_DATA_HOME/koi/agents` ou `~/.local/share/koi/agents` |
| `KOI_LINUX_BUILD_BACKEND` | O backend que o `scripts/build-linux-artifacts.sh` usa em um clone do koi: `docker`, `sbx` ou `container`. Não é o backend de sandbox do projeto, que é `sandbox.backend` |
| `ANTHROPIC_API_KEY` | Uma chave opcional do Claude Code. O `doctor` avisa quando ela não está definida, mas o `claude auth login` também funciona |
| `CODEX_API_KEY`, `OPENAI_API_KEY` | Chaves do Codex. A `CODEX_API_KEY` vence |
| `NO_BROWSER` | `1` esconde o login do Codex pelo navegador, o que ajuda em uma sandbox |

## Login dos agentes

O Yokai não tem login próprio, porque as credenciais ficam em cada agente. Faça login antes de uma execução sem ninguém olhando: uma execução sem credenciais falha logo, em vez de travar.

[Configurar o agente](/docs/koi/agents) mostra a instalação e o login de cada agente. O Gemini CLI e os arquivos de política não são aceitos.

## Rodar a partir de um clone do koi

Para desenvolver o próprio Yokai:

```bash
cargo run -p yokai -- doctor --probe
cargo run -p yokai --
```
