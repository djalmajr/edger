---
id: variables-and-secrets
name: Mudar as variáveis e os segredos de um app
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point, com o cofre de segredos ligado
  - Sessão aberta com a chave root
  - Um app publicado que declara o segredo API_KEY, com GREETING no manifesto e REGION no .env
goal: "Mudar o que um app recebe no ambiente, sem publicar de novo."
start: "Um app publicado que declara o segredo API_KEY, com GREETING no manifesto e REGION no .env."
result: "O app responde com os valores novos, volta aos antigos quando se pede, e nenhum segredo aparece na tela."
files:
  - workers/core/cpanel/src/components/app-data.tsx
  - workers/core/cpanel/src/components/worker-env.tsx
  - workers/core/cpanel/src/components/worker-secrets.tsx
  - workers/core/cpanel/src/components/value-dialog.tsx
surfaces:
  - "operation:GET /api/admin/workers/{name}/env"
  - "operation:PUT /api/admin/workers/{name}/env/{variable}"
  - "operation:POST /api/admin/workers/{name}/env/{variable}/restore"
  - "operation:GET /api/admin/workers/{name}/secrets"
  - "operation:PUT /api/admin/workers/{name}/secrets/{secret}"
  - "operation:POST /api/admin/workers/{name}/secrets/{secret}/restore"
  - "operation:DELETE /api/admin/workers/{name}/secrets/{secret}"
---

## User goal

Mudar o que um app recebe no ambiente, sem publicar de novo.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **abra Applications, entre na tela do app e escolha a aba "Data and secrets"** → o card Variables mostra GREETING vindo do manifesto e REGION do arquivo .env, com o valor de cada uma, e diz que as variáveis são da versão que atende as visitas; em cada linha o ícone de voltar ao valor do pacote fica lá, desligado nas linhas que já têm o valor do pacote, dizendo `The value in use is already the package's: there is nothing to undo.`; o card Secrets diz que o app não tem segredos.
2. **altere GREETING, marque Apply now e salve com "Save"** → o aviso diz que já vale, a origem passa a "Set here" e o app responde com o valor novo.
3. **volte GREETING ao valor do pacote** → a origem volta a ser o manifesto, e o ícone de voltar nessa linha fica desligado de novo com o mesmo motivo.
4. **abra o card Secrets, crie API_KEY com "Add" e marque Apply now** → a versão 1 está em uso, o aviso diz qual versão do app reiniciou, o app recebe o valor e a tela não o mostra.
5. **troque o valor e abra as versões pelo relógio** → o diálogo lista da mais nova para a mais antiga, a em uso marcada, e a coluna "Changed" diz quando cada valor foi escrito.
6. **volte à versão 1 com "Use this one" e Apply now** → a versão em uso passa a 3 e o app recebe de novo o primeiro valor.
7. **revele o valor digitado com o olho antes de salvar, e o escond de novo** → o campo deixa de mascarar e volta a mascarar.
8. **remova API_KEY e confirme com "Delete secret"** → a lista fica vazia.

## Expected result

O app responde com os valores novos, volta aos antigos quando se pede, e nenhum segredo aparece na tela.
