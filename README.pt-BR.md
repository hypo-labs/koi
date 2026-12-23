# koi

[English](README.md) · **Português**

O Koi ajuda agentes de código a levar trabalhos longos de engenharia (ports, migrações, grandes
refatorações, projetos do zero) por muitas sessões. Você define o que muda e como provar que
funciona. O Koi executa as fases, verifica cada uma e só chama você quando precisa de uma decisão
ou quando a entrega está pronta para testar.

- **Junji** guarda o plano, as decisões e o progresso no seu repositório, então qualquer sessão
  ou agente pode seguir com a próxima fase.
- **Yokai** (opcional) executa as fases sozinho, no terminal, num servidor ou no CI, e confere
  cada resultado no disco.

De graça, para sempre, e de código aberto. **Documentação: [koi.hypolabs.co](https://koi.hypolabs.co)**

## Instalar

No macOS ou no Linux:

<!-- x-release-please-start-version -->
```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/getkoi/koi/releases/download/v1.0.0-alpha.20/koi-installer.sh | sh
```
<!-- x-release-please-end -->

```bash
koi setup    # escolha seus agentes de código e instale as skills
koi doctor   # confira a instalação
```

Ou deixe o seu agente de código instalar. Cole este prompt nele:

```text
Instale o koi nesta máquina: leia https://koi.hypolabs.co/install.md e siga os passos.
```

## Usar

No seu projeto, dentro do agente de código:

```text
/junji begin    # analisa o repositório
/junji plan     # define o trabalho e como verificar
/junji refine   # divide em fases
/junji next     # implementa, verifica e faz o commit de uma fase
```

Para deixar o resto rodar sozinho, use `/junji goal`, ou `yokai setup` e depois `yokai` no
terminal. O Yokai usa o binário ACP do agente que está no seu `PATH`, ou um que você instala do
registry ACP com `koi agents install <nome>`. Uma execução nunca baixa um agente. Veja
[Registry de agentes](https://koi.hypolabs.co/docs/koi/agent-registry). O Tori, o conector dentro do Yokai, fala ACP v1
estável com o agente e não guarda nada além de um identificador de sessão. Veja
[Tori, o conector](https://koi.hypolabs.co/docs/architecture/tori).

**Atenção:** o agente age sem pedir confirmação. O Koi foi feito para execuções sem supervisão;
seus sensores e o Git são a rede de segurança. O koi não filtra segredos: os agentes são lembrados de
manter credenciais fora dos commits, mas rodar um scanner de segredos no seu gate e na CI é com você. Veja
[Segurança e privacidade](https://koi.hypolabs.co/docs/koi/security).

## Saiba mais

- [Primeira execução](https://koi.hypolabs.co/guias/first-run)
- [Uma execução completa do Junji](https://koi.hypolabs.co/guias/junji-run)
- [Rodar sozinho](https://koi.hypolabs.co/docs/koi/autonomous)
- [Segurança e privacidade](https://koi.hypolabs.co/docs/koi/security)
- [Configurar o agente](https://koi.hypolabs.co/docs/koi/agents)
- [Tori, o conector](https://koi.hypolabs.co/docs/architecture/tori)
- [Yokai](https://koi.hypolabs.co/docs/yokai)
- [Resumo dos comandos](https://koi.hypolabs.co/docs/koi/cheatsheet)

## Contribuir

Relatos de bugs e pull requests são bem-vindos. O [CONTRIBUTING.md](CONTRIBUTING.md) explica o
build e as verificações, o [AGENTS.md](AGENTS.md) mapeia o repositório e o
[SECURITY.md](SECURITY.md) diz como relatar uma vulnerabilidade.

## Patrocinar

O Koi não tem plano pago nem paywall. Se ele poupa seu tempo, considere
[patrocinar o autor no GitHub](https://github.com/sponsors/matheusps). É bem-vindo, nunca
obrigatório.

## Licença

[MIT](LICENSE)
