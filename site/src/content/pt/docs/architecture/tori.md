# Tori, o conector

Como o Yokai conversa com o seu agente de código. O Tori inicia o programa ACP do agente a cada turno, fala o ACP v1 estável por stdio, responde aos pedidos de permissão e só guarda um identificador de sessão.

O Tori é a parte do Yokai que conversa com o seu agente de código. É uma biblioteca em Rust dentro do binário `yokai` e um cliente do [Agent Client Protocol](https://agentclientprotocol.com) (ACP). O supervisor decide o que um turno deve fazer. O Tori executa o turno e conta o que o agente fez. Ele nunca decide se o trabalho está pronto, porque quem decide é a [verificação no disco](/docs/architecture/verification).

<figure class="diagram" aria-labelledby="dg-turn-caption">
<figcaption id="dg-turn-caption">Um turno, do supervisor ao agente</figcaption>
<div class="diagram-frame" tabindex="0" role="region" aria-labelledby="dg-turn-caption">
<svg viewBox="0 0 560 176" width="560" height="176" role="img" aria-labelledby="dg-turn-title dg-turn-desc">
<title id="dg-turn-title">Como um turno chega ao agente</title>
<desc id="dg-turn-desc">O supervisor entrega um turno ao Tori. O Tori fala ACP versão 1, pela entrada e saída padrão, com o adaptador ACP, que ele inicia como um processo por turno. O adaptador conduz o agente de código. O Tori devolve eventos de progresso ao supervisor.</desc>
<defs><marker id="dg-turn-head" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="8" markerHeight="8" markerUnits="userSpaceOnUse" orient="auto-start-reverse"><path class="dg-head" d="M0 0 8 4 0 8z"/></marker></defs>
<rect class="dg-box" x="0" y="24" width="160" height="48" rx="4"/>
<text class="dg-label" x="80" y="48">Supervisor</text>
<path class="dg-line" d="M164 48H196" marker-end="url(#dg-turn-head)"/>
<text class="dg-note" x="180" y="8">um turno</text>
<rect class="dg-box is-solid" x="200" y="24" width="160" height="48" rx="4"/>
<text class="dg-label is-reverse" x="280" y="48">Tori</text>
<path class="dg-line" d="M364 48H396" marker-end="url(#dg-turn-head)"/>
<text class="dg-note" x="380" y="8">ACP v1, stdio</text>
<rect class="dg-box" x="400" y="24" width="160" height="48" rx="4"/>
<text class="dg-label" x="480" y="48">Adaptador ACP</text>
<path class="dg-line" d="M480 76V116" marker-end="url(#dg-turn-head)"/>
<text class="dg-note is-end" x="468" y="96">um processo por turno</text>
<rect class="dg-box" x="400" y="120" width="160" height="48" rx="4"/>
<text class="dg-label" x="480" y="144">Agente de código</text>
<path class="dg-line is-dashed" d="M280 76V144H80V76" marker-end="url(#dg-turn-head)"/>
<text class="dg-note" x="180" y="160">eventos de progresso</text>
</svg>
</div>
</figure>

Duas palavras separam as peças:

| Palavra | Lado | O que é |
| --- | --- | --- |
| Conector | Yokai | O Tori. Ele roda um turno e devolve o progresso |
| Adaptador ACP | O agente | O programa que faz o agente falar ACP. O Cursor e o OpenCode já servem ACP sozinhos (`cursor-agent acp`, `opencode acp`). O Claude Code e o Codex precisam de um adaptador separado (`claude-agent-acp`, `codex-acp`). O do Antigravity vem do registry ACP |

O Tori inicia um processo do adaptador por turno e o encerra quando o turno acaba, então nada fica rodando entre um turno e outro. Um turno seguinte continua uma conversa religando-se à sessão dela, e não reaproveitando o processo.

## Como um turno roda

1. **Resolver o lançamento.** O Yokai diz ao Tori o que iniciar para aquele nome de agente: o binário ACP do próprio agente no seu `PATH` ou, se não houver, a versão que você instalou com `koi agents install`. Sem nenhum dos dois, o turno falha na hora com "not installed" e o comando de instalação. O Tori confere o lançamento (um programa com caminho absoluto e no máximo 64 argumentos) e nunca procura, baixa ou instala nada. Veja [Onde o Yokai encontra o agente](/docs/koi/agents#onde-o-yokai-encontra-o-agente).
2. **Iniciar o processo.** O Tori inicia o programa direto, sem shell, num grupo de processos próprio. O processo herda o seu ambiente sem filtro. A pasta de trabalho dele não muda (o SDK do ACP não oferece como definir); o agente recebe o repositório como `cwd` da sessão.
3. **Inicializar.** O Tori manda `initialize` com a versão 1 do protocolo e o seu `clientInfo` (`tori`, a versão dele, "Tori (koi)"), e anuncia uma capacidade de cliente, `subagents`. Um agente que responde com outra versão é recusado: "the agent speaks ACP protocol version N; Tori supports version 1". O Tori anota os métodos de login que o agente lista. Se o adaptador sair antes de responder, o turno falha como "exited during startup", com as últimas linhas da saída de erro dele.
4. **Abrir a sessão.** Quando há uma sessão para religar (um turno interrompido do mesmo agente e do mesmo papel, uma continuação depois de uma parada parcial ou uma trilha da economia de tokens), o Tori tenta `session/resume`, se o agente oferecer, senão `session/load`, e abre uma sessão nova com `session/new` se nenhum dos dois der certo. O load repete a conversa antiga; o Tori deixa essa repetição fora do fluxo. Um erro de login no resume ou no load aparece como erro de login, não fica escondido atrás de uma sessão nova. O identificador de sessão do Yokai recebe o id assim que a sessão existe.
5. **Aplicar o modelo e as opções.** Se o turno pede um modelo, o Tori ajusta a opção de modelo do agente. Um modelo que o agente não oferece faz o turno falhar antes do prompt, com a lista do que ele oferece. O esforço e as outras opções de sessão das suas configurações são ajustados do mesmo jeito. Uma opção que o agente não expõe é pulada com um aviso.
6. **Prompt.** O Tori manda o prompt como um bloco de texto. Numa sessão religada que quem chamou pediu para manter, ele manda o prompt curto de continuação em vez do completo.
7. **Fluxo.** Cada `session/update` vira um evento de progresso: texto, raciocínio, chamadas de ferramenta com os diffs, o plano do agente, o título da sessão, o modo, os comandos de barra, as mudanças de opção e o uso. Cada evento perde as sequências de controle do terminal e passa por um limite de tamanho antes de sair do Tori. [Cockpit e modo headless](/docs/architecture/interfaces#o-que-o-fluxo-do-agente-mostra) mostra como eles aparecem.
8. **Motivo de parada.** O agente responde ao prompt com um motivo de parada: `end_turn`, `max_tokens`, `max_turn_requests`, `refusal` ou `cancelled`. O Tori repassa o motivo como veio; o Yokai decide o que ele significa para a execução ([Como um turno pode terminar](/docs/yokai/run#como-um-turno-pode-terminar)).
9. **Esperar os subagentes.** A resposta do prompt não encerra o trabalho de uma sessão filha. Enquanto uma filha informa `running` ou `requires_action`, o Tori mantém a conexão aberta e depois espera dois segundos de silêncio. Um turno sem filhas pula esta etapa. Trabalho que o agente não informa como sessão filha não é esperado, a não ser que quem chamou peça ao Tori para manter o agente aberto até avisar (`yokai turn --wait-for`).
10. **Fechar.** O Tori só manda `session/close` quando o agente aceita e ninguém vai religar a sessão: o turno terminou com `end_turn` e quem chamou não pediu para mantê-la. Turnos que falharam, foram cancelados ou ficaram parciais mantêm a sessão. Depois o adaptador é encerrado: a entrada dele é fechada e, se ainda estiver rodando, ele recebe `SIGTERM` depois de 1 segundo e `SIGKILL` 2 segundos depois.

Duas outras conexões nunca mandam prompt. O `yokai setup` lista os modelos de um agente abrindo e fechando uma sessão (limite de 12 segundos), e o `yokai doctor` roda só o `initialize` (limite de 30 segundos). As duas respondem `cancelled` a qualquer pedido de permissão.

### Cancelamento e tempo esgotado

Um turno para antes da hora quando o Yokai o cancela (você apertou `x`, saiu ou fechou a saída do headless) ou quando o tempo dele acaba (`agent_timeout_secs`, 30 minutos por padrão). Os dois casos seguem o mesmo caminho:

- Antes de o prompt sair, o Tori só para. Ainda não há nada para cancelar do lado do agente.
- Durante o prompt, o Tori manda `session/cancel`, responde `cancelled` a todo pedido de permissão que chegar depois e dá ao agente 5 segundos para encerrar o prompt com `cancelled`.
- O encerramento do processo ganha mais 4 segundos. Se o agente ainda estiver lá, o Tori derruba a conexão, o que mata o grupo de processos inteiro. No pior caso, são uns 9 segundos depois do pedido de parada.

Um turno parado conta como falho, então o identificador da sessão fica guardado e a próxima execução pode se religar. Se o agente encerrar o turno com `end_turn` antes de o cancelamento chegar, o turno conta como concluído. O Yokai espera até 11 segundos por tudo isso, e abortar de novo mata o agente na hora ([Pare uma execução](/docs/yokai/run#pare-uma-execução)).

## Permissões

O agente pede licença antes de algumas chamadas de ferramenta (`session/request_permission`). O Tori responde na hora, conforme o papel do turno:

- Os papéis que escrevem (plan, coder, seal, repair, fix) aprovam tudo.
- Os papéis somente leitura (o juiz, o diagnóstico da recuperação, os jobs de proposta do setup) aprovam leituras, buscas e fetch, e recusam o resto.

O Tori escolhe a opção de uma vez ("allow once", "reject once") em vez da permanente, para que uma execução sem supervisão nunca deixe uma autorização fixa nas configurações do agente. Não há opção para mudar nada disso. O Tori só responde aos pedidos que o agente faz: quais chamadas pedem licença é escolha do agente e da configuração dele. Veja [Segurança e privacidade](/docs/koi/security).

## O que o Tori guarda e emite

- **No disco, só o identificador da sessão.** O `.koi/run/live-session.json` (ou o identificador de uma trilha da economia de tokens, em `.koi/run/session-reuse/`) guarda o id da sessão, o agente e o papel. No macOS e no Linux, só o seu usuário consegue ler. Ele é apagado quando um turno termina sem erro (uma trilha da economia de tokens mantém o dela de propósito), e o setup o deixa fora dos commits. Os registros da execução são do Yokai, não do Tori: o `sessions.jsonl` guarda o motivo de parada e o título da sessão de cada turno, sem sequências de controle.
- **Na memória, com limite.** As últimas 200 linhas da saída de erro do adaptador (512 bytes cada; as 12 últimas aparecem quando um turno falha) e os eventos a caminho da tela: um diff guarda no máximo 8 KiB e 200 linhas de cada lado, a saída de uma ferramenta 4 KiB, um evento de chamada de ferramenta 32 KiB. Quando a tela fica para trás, no máximo 32 chamadas de ferramenta esperam, juntadas pelo id. O agente nunca espera pela tela.
- **Limpo, não filtrado.** Tudo o que o Tori emite perde as sequências de controle do terminal antes de qualquer corte. O Tori não filtra nem esconde segredos no que o agente diz.

[Segurança e privacidade](/docs/koi/security) lista o que é removido e o que não é.

## O que ficou de fora, e por quê

**Arquivos e terminais (`fs/*`, `terminal/*`).** Com eles, o agente pede ao cliente para ler ou gravar um arquivo, ou para rodar um comando num terminal do cliente. Existem para editores, que têm buffers não salvos que o agente precisa ver e painéis de terminal que você acompanha. O Tori não tem nenhum dos dois. Oferecê-los também não confinaria o agente: ele continua com as próprias ferramentas e pode ler, gravar e rodar comandos por conta própria. E restringir esses pedidos só atrapalharia o trabalho que você autorizou ao iniciar a execução. Por isso o agente trabalha no repositório com as ferramentas dele.

**Elicitation.** Permite que o agente faça uma pergunta a você no meio de um turno. Numa execução sem supervisão, não há quem responda.

**Autenticação.** O Tori nunca faz login pelo agente: não chama `authenticate` e não roda comando de login. Quando o agente precisa de login, a execução para com os métodos de login do agente e o jeito de entrar, por exemplo `claude auth login` ([Login dos agentes](/docs/yokai/cli#login-dos-agentes)).

**Ainda não feito.** Compactação, repassar servidores MCP ao agente e manter um processo do adaptador entre turnos. Cada um precisaria de um registro de decisão próprio.

## Cobertura do protocolo

O Tori fala ACP v1 estável e não liga nenhum recurso instável. Aceito quer dizer que o Tori usa o método ou mostra a atualização. Parcial diz o que fica de fora.

### Conexão e sessões

| Área | Situação | Observação |
| --- | --- | --- |
| `initialize` | Aceito | Versão 1 do protocolo conferida, `clientInfo` enviado, só a capacidade `subagents` anunciada; métodos de login e capacidades de sessão lidos |
| Autenticação (`authenticate`, `logout`) | Não aceito | Por decisão. O `yokai doctor` e a mensagem de erro mostram os métodos de login do agente; você entra pela CLI do próprio agente |
| `session/new` | Aceito | O `cwd` é o caminho resolvido do repositório; nenhum servidor MCP e nenhuma pasta extra são passados |
| `session/resume`, `session/load` | Aceito | Para religar um turno interrompido, uma continuação ou uma trilha da economia de tokens. Tenta o resume primeiro; a repetição do load não aparece |
| `session/close` | Parcial | Só quando ninguém vai religar a sessão, e depois de listar modelos. `-32002` (já não existe) conta como fechada |
| `session/list`, `session/delete` | Não aceito | O Yokai mantém o próprio registro de sessões |
| Transporte | Aceito | O stdio do processo filho, um processo por turno |

### Prompt e atualizações

| Área | Situação | Observação |
| --- | --- | --- |
| `session/prompt` | Parcial | O prompt é um bloco de texto. Quem chama pode juntar imagens: até 8, enviadas só a um agente que as aceita. Áudio e recursos embutidos nunca são enviados |
| Trechos de mensagem e de raciocínio | Aceito | O texto é transmitido. Um bloco de imagem, áudio, recurso ou link mostra o tipo, o MIME, o nome e a URI, nunca os dados |
| `user_message_chunk` | Parcial | Só chega na repetição de um load, que não aparece |
| `tool_call`, `tool_call_update` | Aceito | Acompanhados pelo id: título, tipo, status, arquivos e conteúdo. Diffs e texto têm limite. Conteúdo de terminal não acontece |
| `plan` | Aceito | Cada plano substitui o anterior, até 64 itens |
| `available_commands_update` | Parcial | Até 64 comandos de barra listados; o Tori nunca roda nenhum |
| `current_mode_update` | Aceito | Mostrado com o nome do modo |
| `config_option_update` | Aceito | Só os valores que mudaram; uma troca de modelo aparece uma vez |
| `session_info_update` | Aceito | Título e hora da atualização. O Yokai registra o título |
| `usage_update` | Aceito | Alimenta o medidor de contexto e os tokens e o custo do ledger, quando o agente manda |
| Motivos de parada | Aceito | Os cinco, e um mais novo repassado pelo nome |
| `session/cancel` | Aceito | Com cuidado, dentro dos limites acima |

### O que o Tori oferece ao agente

| Área | Situação | Observação |
| --- | --- | --- |
| Pedidos de permissão | Aceito | Respondidos na hora conforme o papel do turno; veja Permissões abaixo |
| Opções de configuração (`session/set_config_option`) | Aceito | Modelo, esforço e outras `session_options`, para opções de lista e de liga/desliga |
| Modos (`session/set_mode`) | Parcial | Nunca é chamado. Um modo que o agente expõe como opção de configuração pode ser ajustado por `session_options` |
| Sistema de arquivos (`fs/*`) | Não aceito | Por decisão, veja abaixo |
| Terminais (`terminal/*`) | Não aceito | Por decisão, veja abaixo |
| Elicitation | Não aceito | Por decisão, veja abaixo |
| Servidores MCP | Não aceito | O Tori não passa nenhum. O agente mantém os servidores MCP que ele mesmo configura |
| Capacidade de plano (`plan_update`, `plan_removed`) | Não aceito | Não é anunciada; ignorada se um agente mandar |
| Avisos (`notice`) | Não aceito | Não é anunciado; ignorado se vier |
| Compactação | Não aceito | Não é anunciada; ignorada se vier |
| Subagentes | Parcial | Anunciado. O Tori acompanha o título e o estado de cada sessão filha, mostra as mudanças como avisos, repassa as chamadas de ferramenta da filha e mantém o turno aberto até nenhuma filha estar trabalhando. O texto, o plano e o uso de uma filha não são repassados |
| Extensões (`_meta`, métodos com `_`) | Parcial | O `_meta` só é lido para o tamanho da janela de contexto de um modelo, e o Tori não manda nenhum. Pedidos de extensão recebem "method not found"; notificações de extensão são ignoradas |

Quando o agente faz um pedido que o Tori não oferece, o SDK responde com o erro JSON-RPC "method not found" e o turno segue.

## Versões

O Tori acompanha o major mais novo do SDK do ACP em Rust (hoje o `agent-client-protocol` 5.6.1) e continua no protocolo v1 estável, sem recurso instável ([ADR-0067](https://github.com/getkoi/koi/blob/main/crates/yokai/docs/adr/0067-latest-acp-sdk-on-stable-protocol-v1.md)). Um major novo do SDK entra quando sai. Uma versão nova do protocolo ou um recurso instável só entra quando estiver estável e o Tori precisar, com um registro de decisão próprio. Um agente que só fala outra versão é recusado no `initialize`.
