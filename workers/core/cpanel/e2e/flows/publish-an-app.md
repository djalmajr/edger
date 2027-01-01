---
id: publish-an-app
name: Publicar um app pela tela
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Sessão aberta com a chave root
  - Um zip válido, um zip sem entrypoint e um zip com um campo inválido no `manifest.yaml`
goal: "Publicar um pacote, vê-lo na lista e abrir o app; saber o motivo quando o pacote é recusado."
start: "Sessão aberta com a chave root e três pacotes, um deles válido."
result: "Só o pacote válido vira app, e ele responde no próprio endereço."
files:
  - workers/core/cpanel/src/main.tsx
  - workers/core/cpanel/src/lib/api.ts
  - workers/core/cpanel/src/lib/versions.ts
surfaces:
  - "operation:GET /api/admin/workers"
  - "operation:POST /api/admin/workers/inspect"
  - "operation:POST /api/admin/workers/install"
---

## User goal

Publicar um pacote, vê-lo na lista e abrir o app; saber o motivo quando o pacote é recusado.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **abra Applications e clique em Deploy app** → o diálogo Deploy an app abre com o botão Deploy desabilitado.
2. **escolha o zip sem entrypoint** → a conferência mostra o nome do arquivo e o motivo do servidor, e Deploy continua desabilitado; o mesmo arquivo, corrigido, pode ser escolhido de novo.
3. **escolha o zip com o campo inválido** → a conferência mostra o motivo da recusa, Deploy continua desabilitado e nenhum app é criado.
4. **escolha o zip válido** → a conferência mostra nome e versão do pacote e Deploy fica ativo; **clique em Deploy** → o diálogo mostra o que o servidor fez: Release command e Health check como Not configured, Activation como Active, a versão padrão e o endereço.
5. **clique em See deployments** → o diálogo fecha e abre a tela Deployments do app novo: "Live now" com a versão publicada; o pacote recusado não entra na lista de Applications.
6. **abra Worker actions da versão e clique em Open this version** → o app abre em outra aba com a resposta esperada.

## Expected result

Só o pacote válido vira app, e ele responde no próprio endereço. O pacote recusado mostra o motivo.

Com `EDGER_APPS_URL`, Open this version abre o app nesse endereço, e a linha do app na lista de Applications mostra esse endereço sem o esquema. Um app que só responde no próprio host abre nesse host; a versão a que nenhum endereço leva mostra `—` na linha do app e o Open this version fica desativado no menu, com o motivo (EDG-204, EDG-221).
