# Jornadas do console

O que uma pessoa faz no console (cPanel), passo a passo, no mesmo formato das
jornadas da WebIDE (`workers/core/webide/e2e/flows/`). Os rótulos são os da
tela em inglês.

Cada jornada tem um ou mais testes num navegador real, contra o binário do
EdgeR, com o título começando pelo `id`: `tests/browser/tests/<id>.e2e.ts`.
Mudou a jornada, mude o teste. Como rodar: `tests/browser/README.md`.

| ID | Meta principal | Passos |
| --- | --- | ---: |
| `sign-in-and-out` | Entrar com a credencial certa e encerrar a sessão | 10 |
| `publish-an-app` | Publicar um pacote e abrir o app | 6 |
| `switch-the-default-version` | Trocar a versão padrão e voltar | 5 |
| `disable-and-enable-a-version` | Tirar uma versão do ar e colocá-la de volta | 5 |
| `read-logs-and-metrics` | Achar as visitas de um app nos logs e nas métricas | 12 |
| `variables-and-secrets` | Mudar o que um app recebe no ambiente, sem publicar de novo | 7 |
| `application-settings` | Ver limites e tarefas do app e usar as ações da zona de risco | 6 |
| `permissions-by-profile` | Ver e fazer só o que o perfil permite | 13 |

`profiles` só aparece quando o perfil muda o que se vê, como em
`permissions-by-profile`.
