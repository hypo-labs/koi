# Segurança e privacidade

O agente age sem pedir confirmação. O que o Koi faz para proteger você, o que ele não faz, o que continua sob sua responsabilidade e como relatar uma vulnerabilidade.

O Koi foi feito para execuções que ninguém acompanha, então o agente trabalha no seu repositório e no seu ambiente sem pedir confirmação. Por isso a segurança é dividida: o Koi faz poucas promessas, que os próprios testes dele conferem, e o resto fica com você.

## Onde o Koi fica

O Koi roda ao lado do agente, e nunca entre o agente e os seus dados. O Yokai inicia o agente e conversa com ele pelo Tori, o conector, usando a entrada e a saída padrão. Daí em diante o agente lê os seus arquivos, usa o seu ambiente e chama o provedor do modelo por conta própria, como faria se você o tivesse iniciado manualmente.

<figure class="diagram" aria-labelledby="dg-trust-caption">
<figcaption id="dg-trust-caption">O koi fica ao lado do agente, não na frente dos seus dados</figcaption>
<div class="diagram-frame" tabindex="0" role="region" aria-labelledby="dg-trust-caption">
<svg viewBox="0 0 560 280" width="560" height="280" role="img" aria-labelledby="dg-trust-title dg-trust-desc">
<title id="dg-trust-title">O seu ambiente, o Yokai e o Tori, o agente de código, o provedor dele e o repositório</title>
<desc id="dg-trust-desc">O agente de código herda o seu ambiente inteiro. O Yokai e o Tori trocam mensagens com o agente por ACP, na entrada e saída padrão. O agente chega ao provedor de IA pela rede por conta própria; o koi não está nesse caminho. O Yokai roda os sensores e grava os registros da execução no repositório, e o agente edita e faz commit ali.</desc>
<defs><marker id="dg-trust-head" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="8" markerHeight="8" markerUnits="userSpaceOnUse" orient="auto-start-reverse"><path class="dg-head" d="M0 0 8 4 0 8z"/></marker></defs>
<rect class="dg-box" x="208" y="16" width="144" height="48" rx="4"/>
<text class="dg-label" x="280" y="40">Seu ambiente</text>
<path class="dg-line" d="M280 68V100" marker-end="url(#dg-trust-head)"/>
<text class="dg-note is-start" x="296" y="84">herdado inteiro</text>
<rect class="dg-box" x="0" y="104" width="144" height="48" rx="4"/>
<text class="dg-label" x="72" y="128">Yokai · Tori</text>
<path class="dg-line" d="M148 128H204" marker-start="url(#dg-trust-head)" marker-end="url(#dg-trust-head)"/>
<text class="dg-note" x="176" y="112">ACP</text>
<rect class="dg-box" x="208" y="104" width="144" height="48" rx="4"/>
<text class="dg-label" x="280" y="128">Agente de código</text>
<path class="dg-line" d="M356 128H412" marker-end="url(#dg-trust-head)"/>
<text class="dg-note" x="384" y="112">rede</text>
<rect class="dg-box" x="416" y="104" width="144" height="48" rx="4"/>
<text class="dg-label" x="488" y="128">Provedor de IA</text>
<path class="dg-line" d="M72 156V212" marker-end="url(#dg-trust-head)"/>
<text class="dg-note is-start" x="88" y="184">sensores, registros</text>
<path class="dg-line" d="M280 156V212" marker-end="url(#dg-trust-head)"/>
<text class="dg-note is-start" x="296" y="184">edita, faz commit</text>
<rect class="dg-box is-solid" x="0" y="216" width="560" height="48" rx="4"/>
<text class="dg-label is-reverse" x="280" y="240">Seu repositório</text>
</svg>
</div>
</figure>

O diagrama diz três coisas:

- **O Koi não tem caminho até o provedor.** O que o agente envia ao modelo, e o que o provedor guarda, nunca passa pelo Koi.
- **O ambiente vai direto para o agente.** O Koi o entrega sem alterar e não guarda cópia.
- **Os dois gravam no seu repositório.** O agente grava a mudança, e o Yokai grava os registros da execução e roda os seus sensores. Nada sai da sua máquina pelo Koi.

## O que o Koi faz

| O Koi | Na prática |
| --- | --- |
| Não guarda prompts, código nem ambiente | O Tori grava um arquivo, o `.koi/run/live-session.json`, para um turno interrompido poder se reconectar. Ele tem o id da sessão, o nome do agente e o papel. No macOS e no Linux só o seu usuário consegue ler, e o setup o põe no `.gitignore` |
| Não envia telemetria | O Koi não informa nada sobre você, o seu código ou as suas execuções |
| Faz uma chamada de rede | No máximo uma vez por dia, em um terminal interativo, o Koi lê em `koi.hypolabs.co` a lista pública de versões para avisar quando o `koi update` tem novidade. O CI, o modo headless e a sandbox pulam essa chamada, e `KOI_NO_UPDATE_CHECK` a desliga |
| Usa um token do GitHub só como reserva | O `koi update` lê a versão mais nova em `koi.hypolabs.co`. Só quando isso falha ele lê `GITHUB_TOKEN`, `GH_TOKEN` ou o token do `gh auth token`, e o envia para a API do GitHub, para consultar a versão. O Koi não guarda o token, e nenhum outro comando o lê |
| Mantém o Tori fora da rede | O Tori inicia o programa do agente que recebe e não tem código de rede, de download nem de instalação |
| Remove sequências de controle do terminal | Cores, títulos de janela, movimentos de cursor e limpezas de tela saem do texto do agente antes de ele chegar ao seu terminal, a um log de CI ou a um arquivo da execução. Quebras de linha e tabulações ficam, então o texto do agente não consegue comandar o seu terminal |
| Só instala agentes com checksum conferido | O `koi agents install` confere um sha256 e recusa um agente que não consegue verificar. Uma execução nunca baixa, instala nem atualiza um agente. Veja [Como o koi confere o que instala](/docs/koi/agents#como-o-koi-confere-o-que-instala) |
| Lembra os agentes de deixar credenciais fora dos commits | Quatro camadas de prompt em cada fase. Veja [A checagem de segredos](#a-checagem-de-segredos) |

Essas promessas são testadas. Toda mudança no Koi roda verificações que falham se o Tori gravar um arquivo novo, acessar a rede, oferecer ao agente acesso a arquivos ou ao terminal, rodar o agente por um shell, instalar um agente durante uma execução ou deixar passar uma sequência de controle.

Toda mudança no código Rust também roda o `cargo deny`. Ele falha com uma vulnerabilidade conhecida, um crate sem manutenção, uma licença fora da lista permitida ou uma dependência de fora do crates.io. As regras e cada exceção aceita ficam no [`deny.toml`](https://github.com/getkoi/koi/blob/main/deny.toml).

## O que o Koi não faz

Cada limite decorre do lugar em que o Koi fica. A última coluna diz o que cobre aquele ponto.

| O Koi não | Por quê | O que cobre |
| --- | --- | --- |
| Filtra o ambiente que o agente herda | O agente precisa das suas variáveis, credenciais e ferramentas com login para compilar, testar e chamar os seus serviços | O ambiente e as credenciais que [você escolhe](#suas-responsabilidades) |
| Pede confirmação | Em uma execução sem ninguém por perto, não há quem responda. O agente pode editar qualquer arquivo do repositório e rodar qualquer comando que o seu usuário roda | A [sandbox](/docs/architecture/sandbox) e a revisão dos commits |
| Mascara segredos no que o agente diz ou grava | Tudo o que o Koi repassa sai do seu agente e dos seus sensores e vai para o seu terminal e o seu repositório, então um filtro ali seria um palpite | Um scanner de segredos no seu gate e no CI |
| Controla o que o agente envia ao provedor | O agente conversa com o modelo por conta própria | Os termos e as configurações do provedor |
| Varre o repositório ou o histórico | A checagem de segredos olha só as mudanças da fase atual | Uma varredura do histórico antes de o repositório ficar público |
| Guarda um log do tráfego | Um log seria o único lugar com a conversa inteira | Nada: não há log para proteger |

Dois detalhes completam a tabela:

- **Os turnos somente leitura são a exceção ao "sem confirmação".** O juiz, o diagnóstico da recuperação e os trabalhos de proposta do setup só conseguem ler, buscar e consultar. A flag `--permission` e a chave `permission:` antigas foram removidas.
- **O Tori não oferece ao agente acesso próprio a arquivos nem ao terminal.** O ACP permite que um agente peça ao cliente para ler e gravar arquivos, rodar terminais ou fazer uma pergunta ao usuário. O Tori não oferece nada disso, então o agente usa as próprias ferramentas. [Tori, o conector](/docs/architecture/tori) lista o que ele aceita.

## Suas responsabilidades

O Koi dá ao agente o acesso que você dá ao Koi. Estas partes são só suas.

| Quando | O que fazer | Por quê |
| --- | --- | --- |
| Antes de rodar | Inicie o Yokai em um shell que tenha só o que o projeto precisa | O agente herda toda variável exportada, toda ferramenta com login e todo arquivo que o seu usuário consegue ler |
| | Use credenciais com o menor escopo possível e vida curta | Um token de um só repositório, que vence amanhã, faz muito menos estrago em um log vazado do que um token pessoal com acesso total |
| | Use uma [sandbox](/docs/yokai/sandbox) ou uma branch descartável quando não confiar no repositório ou na tarefa | A sandbox tem só o que você pôs nela, e a branch limita o que chega ao seu histórico |
| Depois de cada fase | Revise os commits antes de dar push ou merge | Cada fase vira um commit que você consegue ler e reverter. Nada chega a um remoto sem uma diretriz permanente sua ou um push seu |
| | Rode um scanner de segredos nos seus [sensores](/docs/yokai/sensors) e no CI, e ligue a varredura de segredos e a proteção de push no seu host Git | Essas verificações são determinísticas. A checagem dos agentes é só um lembrete |
| Ao longo do tempo | Mantenha os agentes atualizados e siga a política de segurança de cada provedor | O `koi agents update` cobre os agentes que o Koi instalou. Os termos do provedor decidem o que acontece com o código que o agente lê |
| | Mantenha seguros os seus dispositivos, repositórios e backups | Os registros da execução em `.koi/run/` entram no commit com o resto do repositório |
| | Varra o histórico inteiro antes de tornar um repositório público | Um segredo que entrou em um commit e saiu meses atrás continua em todo clone |

## A checagem de segredos

O Koi não filtra segredos, então ele pede aos agentes que os deixem fora dos commits. Os prompts levam esse pedido em quatro camadas de cada fase, e um achado em qualquer uma devolve o trabalho ao Build em vez de deixá-lo virar commit.

<figure class="diagram" aria-labelledby="dg-secrets-caption">
<figcaption id="dg-secrets-caption">Uma credencial tem quatro chances de ser pega antes do commit</figcaption>
<div class="diagram-frame" tabindex="0" role="region" aria-labelledby="dg-secrets-caption">
<svg viewBox="0 0 560 216" width="560" height="216" role="img" aria-labelledby="dg-secrets-title dg-secrets-desc">
<title id="dg-secrets-title">Coder, juiz, Seal e recuperação antes do commit</title>
<desc id="dg-secrets-desc">A mudança vai do coder para o juiz, depois para o Seal e então para o commit. Um achado bloqueante do juiz volta para o coder. Quando o Seal segura o commit, a recuperação assume e concede outro Build, que volta para o coder; a recuperação nunca faz commit por cima do achado.</desc>
<defs><marker id="dg-secrets-head" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="8" markerHeight="8" markerUnits="userSpaceOnUse" orient="auto-start-reverse"><path class="dg-head" d="M0 0 8 4 0 8z"/></marker></defs>
<rect class="dg-box" x="0" y="24" width="104" height="48" rx="4"/>
<text class="dg-label" x="52" y="48">Coder</text>
<path class="dg-line" d="M108 48H148" marker-end="url(#dg-secrets-head)"/>
<rect class="dg-box" x="152" y="24" width="104" height="48" rx="4"/>
<text class="dg-label" x="204" y="48">Juiz</text>
<path class="dg-line" d="M260 48H300" marker-end="url(#dg-secrets-head)"/>
<rect class="dg-box" x="304" y="24" width="104" height="48" rx="4"/>
<text class="dg-label" x="356" y="48">Seal</text>
<path class="dg-line" d="M412 48H452" marker-end="url(#dg-secrets-head)"/>
<rect class="dg-box is-solid" x="456" y="24" width="104" height="48" rx="4"/>
<text class="dg-label is-reverse" x="508" y="48">Commit</text>
<path class="dg-line is-dashed" d="M204 76V112H76V76" marker-end="url(#dg-secrets-head)"/>
<text class="dg-note" x="140" y="128">achado bloqueante</text>
<path class="dg-line is-dashed" d="M356 76V148" marker-end="url(#dg-secrets-head)"/>
<text class="dg-note is-start" x="372" y="112">segura o commit</text>
<rect class="dg-box" x="304" y="152" width="104" height="48" rx="4"/>
<text class="dg-label" x="356" y="176">Recuperação</text>
<path class="dg-line is-dashed" d="M300 176H28V76" marker-end="url(#dg-secrets-head)"/>
<text class="dg-note" x="164" y="192">concede outro Build</text>
</svg>
</div>
</figure>

| Camada | Olha | Quando encontra uma credencial |
| --- | --- | --- |
| Coder | As próprias mudanças, antes de encerrar cada turno | Corrige no mesmo turno, e cita o segredo pelo nome da variável, nunca pelo valor |
| Juiz | As linhas que o diff acrescenta e os arquivos novos | Relata um achado bloqueante com o arquivo, a linha e o tipo de segredo. O Build roda de novo |
| Seal | Só as mudanças em stage, antes do commit | Deixa de fora e ignora um arquivo que não deveria ser versionado, como o `.env`, e faz o commit. Um valor colado no código segura o commit |
| Recuperação | O achado que o Seal registrou | Nunca faz commit por cima dele. O Diagnose concede outro Build para remover o valor |

A checagem tem três limites. Ela cobre só as mudanças da fase atual, nunca o repositório inteiro nem o histórico. Ela procura só credenciais (tokens, chaves e senhas), e não bugs ou vulnerabilidades. E nenhum relato traz um valor: o achado cita o arquivo, a linha e o tipo de segredo.

> A checagem influencia um agente e não garante nada. Um agente pode deixar passar uma credencial, avaliá-la mal ou pular a etapa. A garantia vem de um scanner de segredos no seu gate e no CI, e da proteção de push no seu host Git.

[Como uma fase roda](/docs/architecture/phases#credenciais-fora-do-commit) percorre cada camada e mostra o que acontece quando o Seal segura um commit.

## Se uma credencial vazar

Trate como exposta uma credencial que apareceu em um log, em um arquivo da execução ou em um commit, mesmo que você tenha percebido rápido.

1. **Troque na hora.** Revogue o valor antigo e emita um novo.
2. **Descubra até onde ela foi.** Uma árvore de trabalho é local, mas um commit viaja com todo push, clone, fork e execução de CI que o viu. Um log de CI dura enquanto o CI o guardar.
3. **Limpe o que estiver ao seu alcance.** Tire o valor da árvore, e do histórico se a sua política exigir. Reescrever o histórico não alcança forks, clones nem caches, e por isso a troca vem primeiro.
4. **Feche a brecha.** Acrescente o scanner ou a proteção de push que teria barrado o vazamento, e reduza o escopo da credencial para o próximo custar menos.

## Relatar uma vulnerabilidade

Relate em privado, como o [SECURITY.md](https://github.com/getkoi/koi/blob/main/SECURITY.md) descreve, e não abra uma issue pública.
