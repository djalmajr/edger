---
id: publish-an-app
name: Publicar um app pela tela
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Sessão aberta com a chave root
  - Um zip válido, um zip sem entrypoint e um zip com um campo inválido no `manifest.yaml`
goal: "Publicar um pacote com uma nota, vê-lo na lista e abrir o app; saber o motivo quando o pacote é recusado."
start: "Sessão aberta com a chave root e três pacotes, um deles válido."
result: "Só o pacote válido vira app, e ele responde no próprio endereço; a nota fica no histórico."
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

Publicar um pacote com uma nota, vê-lo na lista e abrir o app; saber o motivo
quando o pacote é recusado (EDG-221).

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **abra Applications e clique em Publish app** → o diálogo Publish a version abre com o botão Publish desabilitado e o campo "What changed (optional)".
2. **escolha o zip sem entrypoint** → a conferência mostra o nome do arquivo e o motivo do servidor, e Publish continua desabilitado; o mesmo arquivo, corrigido, pode ser escolhido de novo.
3. **escolha o zip com o campo inválido** → a conferência mostra o motivo da recusa, Publish continua desabilitado e nenhum app é criado.
4. **escolha o zip válido, escreva uma nota e clique em Publish** → o card mostra o nome, o tamanho e a contagem de arquivos do pacote, com a versão e o endereço; ao publicar, o mesmo diálogo diz que a versão está no ar, com o pacote instalado, a troca de tráfego e o botão Open com o endereço; **feche** → abre a tela Deployments do app novo com a nota do pacote na linha do que está no ar; o pacote recusado não entra na lista de Applications.
5. **na tela do app, clique em Publish na barra do cabeçalho, publique a segunda versão com outra nota e feche** → o diálogo diz que a versão nova está no ar e que a anterior continua instalada, para voltar; a tela do app permanece aberta, com a versão nova respondendo no endereço sem versão.
6. **clique de novo em Publish na barra e escolha um zip de outro app** → o diálogo diz que o pacote é daquele app, não deste, e Publish fica desabilitado; **feche e clique em Open** → o app abre em outra aba com a resposta esperada.

## Expected result

Só o pacote válido vira app, e ele responde no próprio endereço. O pacote
recusado mostra o motivo, o pacote de outro app é recusado na tela do app, e a
nota publicada fica no histórico.

Com `EDGER_APPS_URL`, Open abre o app nesse endereço, e a linha do
app na lista de Applications mostra esse endereço sem o esquema. Um app que só
responde no próprio host abre nesse host; a versão a que nenhum endereço leva
mostra `—` na linha do app, e o Open do cabeçalho fica desativado,
com o motivo (EDG-204, EDG-221).
