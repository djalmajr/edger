---
id: disable-and-enable-a-version
name: Desabilitar e habilitar uma versão
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Sessão aberta com a chave root
  - Um app com as versões 1.0.0 e 1.1.0 habilitadas, a 1.1.0 como padrão
goal: "Tirar uma versão do ar sem apagar nada e colocá-la de volta."
start: "Um app com as versões 1.0.0 e 1.1.0 habilitadas, a 1.1.0 como padrão."
result: "A versão desabilitada não responde em endereço nenhum, e volta a responder quando é habilitada."
files:
  - workers/core/cpanel/src/components/app-deployments.tsx
  - workers/core/cpanel/src/components/version-actions.tsx
  - workers/core/cpanel/src/components/confirm-dialog.tsx
  - workers/core/cpanel/src/lib/api.ts
  - workers/core/cpanel/src/lib/versions.ts
surfaces:
  - "operation:GET /api/admin/workers"
  - "operation:POST /api/admin/workers/{name}/disable"
  - "operation:POST /api/admin/workers/{name}/enable"
  - "operation:DELETE /api/admin/workers/{name}"
---

## User goal

Tirar uma versão do ar sem apagar nada e colocá-la de volta.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **abra Applications e clique no nome do app** → a tela Deployments mostra "Live now" com a 1.1.0 e a nota de quando e por quem ela entrou no ar; a linha da 1.0.0 no histórico oferece "Go back to this one", o menu da 1.1.0 tem Disable version, e as duas respondem.
2. **abra Worker actions da 1.1.0 e clique em Disable version** → 1.0.0 passa a atender; o menu da 1.1.0 mostra Enable version e Open this version desabilitado com o motivo ("A disabled version does not answer."); o endereço dela responde 404 e o endereço sem versão passa para 1.0.0.
3. **abra Worker actions da 1.1.0 e clique em Enable version** → ela volta a responder no próprio endereço e, por ser a mais nova, também no endereço sem versão; a 1.0.0 volta a oferecer "Go back to this one".
4. **abra Worker actions da 1.1.0 e clique em Disable version enquanto a API falha** → o motivo aparece na tela do app, com o foco nele, e a versão continua como estava. Na tentativa seguinte, o aviso some.
5. **abra Worker actions da 1.0.0, clique em Delete version e confirme enquanto a API falha** → a confirmação continua aberta e diz o motivo, com o foco nele; nada é apagado. Depois, apague de verdade: o histórico mantém a linha da 1.0.0 com "Package removed".
6. **desabilite a 1.1.0 e abra a lista de Applications** → o app continua com a versão que atende (1.0.0) e nunca aparece como "Off"; **entre na tela do app, abra Worker actions da 1.0.0, a única habilitada, e clique em Disable version** → aparece uma confirmação dizendo que o endereço do app para de responder; Cancel mantém a 1.0.0 habilitada e confirmar desabilita, a tela mostra que nenhuma versão atende às visitas, e o endereço sem versão responde 404.

## Expected result

A versão desabilitada não responde em endereço nenhum, e volta a responder quando é habilitada.
