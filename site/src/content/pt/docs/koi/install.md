# Instalar

Para o Koi 1.0 alpha. Instale a CLI koi com o instalador de shell e rode koi setup para adicionar a skill Junji ao seu agente de código e, se quiser, o yokai. Confira com koi doctor e atualize com koi update.

Estas instruções valem para o Koi 1.0 alpha. Versões anteriores eram instaladas a partir de um clone com `./install.sh`. Se você usava o antigo comando `koi` de preparação de projeto, veja [Migrar da CLI do Koi](/guias/migrate-cli).

## O que você instala

Um instalador coloca o comando `koi` na sua máquina. Depois, `koi setup` instala o resto na mesma versão:

- A skill Junji vai para o seu agente de código. Ela basta para planejar e executar fases você mesmo com `/junji next`. Os comandos de quadro dela são `koi board status` e `koi board move`, então o Junji precisa do `koi` no seu `PATH`.
- A skill auxiliar do Yokai, opcional (sensores, avaliação de tiers, imagens de sandbox).
- O binário `yokai`, opcional, que executa fases preparadas sem supervisão. O `koi setup` pergunta antes de instalá-lo.

`koi doctor` confere tudo, e `koi update` leva tudo junto para uma versão mais nova.

<figure class="diagram" aria-labelledby="dg-install-caption">
<figcaption id="dg-install-caption">Um instalador, um setup</figcaption>
<div class="diagram-frame" tabindex="0" role="region" aria-labelledby="dg-install-caption">
<svg viewBox="0 0 560 184" width="560" height="184" role="img" aria-labelledby="dg-install-title dg-install-desc">
<title id="dg-install-title">Instalando o koi</title>
<desc id="dg-install-desc">O instalador do koi coloca o binário koi no seu PATH. Depois, koi setup copia a skill Junji para o seu agente de código e, se você quiser, instala o binário yokai da mesma versão. koi doctor confere os dois.</desc>
<defs><marker id="dg-install-head" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="8" markerHeight="8" markerUnits="userSpaceOnUse" orient="auto-start-reverse"><path class="dg-head" d="M0 0 8 4 0 8z"/></marker></defs>
<rect class="dg-box" x="0" y="24" width="192" height="48" rx="4"/>
<text class="dg-label" x="96" y="48">koi-installer.sh</text>
<path class="dg-line" d="M196 48H220" marker-end="url(#dg-install-head)"/>
<rect class="dg-box" x="224" y="24" width="144" height="48" rx="4"/>
<text class="dg-label" x="296" y="48">Binário koi</text>
<path class="dg-line" d="M372 48H396" marker-end="url(#dg-install-head)"/>
<rect class="dg-box is-solid" x="400" y="24" width="160" height="48" rx="4"/>
<text class="dg-label is-reverse" x="480" y="48">koi setup</text>
<path class="dg-line" d="M416 76V96H296V116" marker-end="url(#dg-install-head)"/>
<rect class="dg-box" x="0" y="120" width="192" height="48" rx="4"/>
<text class="dg-label" x="96" y="144">Agente de código</text>
<path class="dg-line" d="M220 144H196" marker-end="url(#dg-install-head)"/>
<rect class="dg-box" x="224" y="120" width="144" height="48" rx="4"/>
<text class="dg-label" x="296" y="144">Skill Junji</text>
<rect class="dg-box" x="400" y="120" width="160" height="48" rx="4"/>
<text class="dg-label" x="480" y="144">Binário yokai</text>
<path class="dg-line is-dashed" d="M480 76V116" marker-end="url(#dg-install-head)"/>
<text class="dg-note is-start" x="496" y="96">opcional</text>
</svg>
</div>
</figure>

## Deixe o seu agente instalar

Se o seu agente de código já está instalado, cole isto nele:

<InstallPrompt />

O agente lê [o guia de instalação](https://koi.hypolabs.co/install.md), roda o instalador e o `koi setup --yes`, confere o resultado com `koi doctor` e conta o que instalou. Ele instala a skill Junji em todos os agentes que encontrar e deixa o Yokai de fora; `koi setup --yes` adiciona o Yokai depois. Reinicie o agente em seguida para ele carregar a skill.

Os passos abaixo fazem o mesmo à mão, com todas as escolhas.

## 1. Instale um agente de código

Instale um agente de código e entre na sua conta nele. Para usar só o Junji, serve qualquer agente que carregue skills. O Yokai aceita Claude Code, Codex, Cursor CLI, OpenCode e Google Antigravity.

O Yokai também precisa do programa ACP do agente, que você instala depois do koi. [Configurar o agente](/docs/koi/agents) mostra a instalação e o login de cada um.

## 2. Instale o koi

No macOS ou no Linux, rode o instalador de shell desta versão:

<!-- x-release-please-start-version -->
```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/getkoi/koi/releases/download/v1.0.0-alpha.20/koi-installer.sh | sh
```
<!-- x-release-please-end -->

O instalador coloca o `koi` em `$CARGO_HOME/bin`, que é `~/.cargo/bin` se você não mudou nada, e termina pedindo que você rode `koi setup`. Confira se essa pasta está no seu `PATH`.

## 3. Rode o koi setup

```bash
koi setup
```

O setup encontra os agentes de código da sua máquina (Claude Code, Codex, Cursor, OpenCode, Gemini CLI) e pergunta em duas telas:

1. Quais agentes recebem a skill Junji. Os agentes encontrados já vêm marcados. Mova com as setas e marque com espaço.
2. O que mais instalar, cada item um Sim ou Não que você troca com as setas esquerda e direita:
   - O `yokai` (padrão: sim). Ele roda o `yokai-installer.sh` da mesma release, então o `yokai` fica ao lado do `koi`, na mesma versão.
   - A skill auxiliar do Yokai, opcional.
   - De onde vêm as skills, quando o Node está instalado. O padrão é o arquivo `koi-skills.tar.gz` da release deste koi, para que as skills sempre combinem com o binário. A outra opção é `npx skills add getkoi/koi`.

Enter na segunda tela instala. Esc antes disso sai sem mudar nada. Depois o setup mostra cada passo enquanto roda e termina com um resumo e o próximo comando.

<Clip name="koi-setup" />

Se o agente já estava aberto, reinicie-o ou recarregue as skills. Digite `/junji` no agente para confirmar que ele vê a skill.

A tela usa as cores do seu terminal. Defina `NO_COLOR=1` para tirar as cores e `KOI_REDUCED_MOTION=1` para tirar as animações.

### Em scripts e CI

O `koi setup --yes` aceita os padrões sem perguntar. Sem terminal, o `koi setup` não tenta adivinhar e pede `--yes`.

| Opção | O que faz |
| --- | --- |
| `--agent claude --agent codex` | Escolhe os agentes que recebem as skills |
| `--no-helper-skill` | Pula a skill auxiliar do Yokai |
| `--no-yokai` | Pula o binário `yokai` |
| `--skills-archive <caminho>` | Usa um arquivo de skills local |

O setup só instala para os agentes que detectou ou que você indicou. Ele detecta um agente pela pasta dele (`~/.claude`, `~/.codex`, `~/.cursor`, `~/.config/opencode` ou `~/.gemini`) ou pelo programa no `PATH`.

Se não acha nenhum, o assistente ainda deixa você escolher. Já o `koi setup --yes` para e pede `--agent`, por exemplo `koi setup --yes --agent claude`.

### Sem o koi setup

`npx skills add getkoi/koi --skill junji` (ou `--skill yokai`) instala uma skill em qualquer agente. No Claude Code, as skills também são plugins. O marketplace é o repositório [getkoi/koi](https://github.com/getkoi/koi), o mesmo do Junji, do Yokai e deste site:

```text
/plugin marketplace add getkoi/koi
/plugin install junji@getkoi
```

Nos dois casos, o Junji continua precisando do `koi` para os comandos de quadro. Quando o `koi` falta, a skill para e mostra o comando de instalação. Ela só edita o quadro à mão se você recusar.

## 4. Confira a instalação

```bash
koi doctor
```

O `koi doctor` não altera nada. Ele mostra:

- As versões do `koi` e do `yokai`, e se elas batem.
- As skills instaladas em cada agente, com a versão comparada à do `koi`.
- Problemas de `PATH`, como uma cópia antiga escondendo a nova.

Dentro de um projeto Junji, ele também mostra o progresso do quadro e roda o `yokai doctor`. Esse confere o Git, o agente e o adaptador, os arquivos da execução e a revisão do gate.

Em um repositório sem execução do Junji, as checagens do projeto são puladas. Rode `/junji begin` no agente primeiro.

Para conferir também o login do agente:

```bash
yokai doctor --probe
```

Para uma olhada rápida, rode `koi` sem comando. Ele lista o que está instalado, marca o que está atrasado e termina com o comando a rodar em seguida. Ele não muda nada e não acessa a rede, então o `koi doctor` continua sendo a checagem completa.

<Clip name="koi-status" />

## Atualizações

```bash
koi update
```

O `koi update` instala a versão mais nova do `koi` e do `yokai`, a mesma para os dois. Depois copia de novo as skills que o `koi setup` instalou, para que combinem.

- No terminal, ele mostra as três etapas enquanto rodam, cada uma com o que encontrou (por exemplo `1.0.0-alpha.9 → 1.0.0-alpha.10`), e termina com um resumo. Esc durante a abertura sai sem mudar nada.
- Em um script, ele imprime linhas simples.
- Ele não mexe nos agentes. O `koi agents update` atualiza os que o koi instalou, e o `koi doctor` avisa quando um deles tem versão nova.
- Enquanto o Koi estiver em alpha, beta ou release candidate, ele segue as pré-versões.

O `koi update` lê a versão mais nova em `koi.hypolabs.co` e baixa os instaladores da release no GitHub. Não precisa de conta no GitHub nem de token.

Se o `koi.hypolabs.co` estiver fora do ar, ele consulta a API do GitHub. Sem token, o GitHub aceita 60 requisições por hora por endereço IP, e um endereço compartilhado (escritório, VPN, NAT da operadora) pode esgotar esse limite. Só nesse caso, o `koi update` usa um token quando encontra um:

- `GITHUB_TOKEN` ou `GH_TOKEN`. O repositório é público, então o token não precisa de escopos.
- Senão, o token com que a [GitHub CLI](https://cli.github.com) está logada (`gh auth login`).

O `koi` e o `yokai` avisam sobre uma versão nova no máximo uma vez por dia ("koi X available — run `koi update`"). Eles nunca se atualizam sozinhos e ficam em silêncio em CI, em execuções headless e no sandbox.

## Testar uma branch

Isto é para quem trabalha no próprio Koi. O comando compila do código-fonte, então precisa do Git e de um toolchain Rust.

```bash
koi try minha-branch
```

O `koi try` compila o `koi` e o `yokai` a partir de uma branch, uma tag, um commit ou o número de um pull request. Até você encerrar, o `koi` e o `yokai` instalados rodam esse build, e as skills que o `koi setup` instalou são trocadas pelas da branch.

- Dentro de um checkout do Koi, a branch é lida desse checkout, com push ou sem. Só o que está em commit entra no build.
- Fora de um checkout, e para o número de um pull request, como `koi try 164`, ela vem do GitHub.
- `koi try` sem mais nada mostra o que está ativo.
- O `koi doctor` e o `koi` mostram uma linha `tryout` enquanto houver um ativo.

```bash
koi try --off
```

O `koi try --off` volta para a versão instalada e devolve as skills que foram trocadas. A versão instalada nunca é substituída, então isso funciona mesmo quando o build não inicia. Com `--purge`, ele também apaga o cache de build, que ocupa algumas centenas de megabytes.

Enquanto um tryout está ativo, o `koi update` se recusa a rodar. O modo sandbox fica fora do tryout: ele continua baixando o `yokai` Linux da release.

## Modo sandbox

O modo sandbox não pede nada a mais. Na primeira execução em sandbox, o Yokai baixa da release do GitHub o `yokai` para Linux da mesma versão, confere o sha256 e guarda uma cópia. `yokai doctor` mostra qual cópia será usada. Veja [Sandboxes](/docs/yokai/sandbox#binários-linux).

## O que pode dar errado

Comece pelos doctors na raiz do repositório. Eles não mudam nada.

```bash
koi doctor              # versões, skills por agente, PATH; roda o yokai doctor em um projeto Junji
yokai doctor --probe    # também contata o agente para confirmar o login
```

Quando uma etapa do `koi setup` falha, a tela marca a etapa, diz que as etapas seguintes não rodaram e mostra o motivo abaixo. Corrija a causa e rode `koi setup` de novo.

<Clip name="koi-setup-failure" />

### Junji

| Sintoma | Causa | Correção |
| --- | --- | --- |
| O agente não reconhece `/junji` | A skill não está instalada para esse agente, ou o agente não foi reiniciado | Rode `koi setup`, como no [passo 3](#3-rode-o-koi-setup), e reinicie o agente ou recarregue as skills |
| `/junji` sem verbo roda `begin` em um projeto que você já começou | Não há `BOARD.json` nem `BACKLOG.md` em `.koi/run/` | Confira a branch e a pasta. Uma execução consolidada não tem quadro |
| O Junji se recusa a gravar: os dois formatos de quadro existem | `BOARD.json` e `BACKLOG.md` estão os dois em `.koi/run/` | Mantenha o arquivo que a execução usa e apague o outro |
| O `next` para: duas fases em andamento | Dois cartões estão em `planning`, `building` ou `sealing` | Volte para `todo` o que não está de fato em andamento |
| Aparecem arquivos na raiz do repositório (`PLAN.md`, `phases/`) | O agente ignorou a regra de caminhos | Mova-os para `.koi/run/` e lembre o agente |
| O agente para e pede que você instale o koi | Os comandos de quadro do Junji são `koi board status` e `koi board move`, e o `koi` não está no `PATH` | Rode o comando do `koi-installer.sh` que o agente mostra (veja o [passo 2](#2-instale-o-koi)) e depois `koi setup`. Recuse só se quiser que o agente edite o `BOARD.json` à mão |
| `koi doctor`: versão da skill diferente da do koi | A skill foi copiada por um koi mais antigo, ou por `npx skills add` de outro commit | `koi update`, ou `koi setup --sync` para copiar as skills de novo na versão atual |
| Sobrou um `BOARD.json.move.lock` | Deixado pelo antigo script de quadro em Node | Apague-o. O `koi board` trava a pasta do quadro |

### Instalação e verificação inicial do Yokai

Problemas para instalar o agente ou fazer login nele estão em [Configurar o agente](/docs/koi/agents#se-não-funcionar).

| Sintoma | Causa | Correção |
| --- | --- | --- |
| `koi: command not found` ou `yokai: command not found` | A pasta de instalação não está no `PATH` | Adicione `~/.cargo/bin` (onde o instalador de shell coloca os dois) ao `PATH`, ou rode o instalador de novo. O `koi doctor` também aponta uma cópia antiga que vem antes no `PATH` |
| `koi doctor`: `yokai` diferente do koi | Os dois binários vêm de releases diferentes | `koi update` instala a mesma release dos dois |
| `koi update`: o GitHub recusou a consulta de releases | O `koi.hypolabs.co` estava fora do ar, então o koi consultou a API do GitHub, que sem token aceita 60 requisições por hora por endereço IP | Rode `koi update` de novo mais tarde, ou entre com `gh auth login`, ou defina `GITHUB_TOKEN` ou `GH_TOKEN` |
| Doctor: skill `junji` não instalada | O doctor não achou a skill nas pastas de skills do agente | Rode `koi setup`. A skill auxiliar `yokai` é opcional |
| O `koi agents install` recusa um agente `uvx` | O koi ainda não consegue conferir pacotes Python | Instale o agente você mesmo e coloque o binário dele no `PATH` |
| Doctor: `update available … koi agents update <nome>` | O registry em cache tem uma versão mais nova que a instalada pelo koi | Rode `koi agents update <nome>` quando quiser. Uma execução nunca atualiza sozinha |
| Doctor: agente marcado como não verificado | O nome é um id do registry fora dos cinco agentes verificados | Pode funcionar, mas o koi não testa. Prefira `claude`, `codex`, `cursor`, `opencode` ou `antigravity` |
| Doctor: working folder ✗ | Não existe `.koi/run/`, ou você não está na raiz do repositório | Rode `/junji begin`, `plan` e `refine` primeiro |
| `not a git repo` | A pasta não está dentro de um repositório Git | Rode `git init` e faça um primeiro commit |
| `` `…` is not an agent name `` | `agent` não é um dos cinco nomes nem um id do registry (espaços, maiúsculas ou caminhos não são nomes) | Use `claude`, `codex`, `cursor`, `opencode`, `antigravity` ou um id do `koi agents list`, ou escolha um agente no `yokai setup` |
| Configuração antiga encontrada | `config.yml` ou `sandbox.yml` antigos da CLI do Koi | Rode `yokai migrate` e resolva os conflitos que ele listar |
| `tiers.medium must list at least one candidate` | Uma faixa de tier é uma lista vazia | Adicione um candidato, ou rode `yokai setup` de novo |

Para falhas de gate, de sandbox, de Build e de recuperação durante uma execução, veja [Problemas na execução](/docs/yokai/troubleshooting).

Próximo passo: [Primeira execução](/guias/first-run).
