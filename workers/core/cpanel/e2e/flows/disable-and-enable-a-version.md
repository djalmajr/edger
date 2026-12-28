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
  - workers/core/cpanel/src/main.tsx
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

1. No entry point, **abra Workers e expanda o app** → 1.1.0 aparece como Default, 1.0.0 como Enabled, e as duas respondem.
2. **abra Worker actions da 1.1.0 e clique em Disable version** → ela aparece como Disabled, com Open URL desabilitado e um traço na coluna Health; o endereço dela responde 404 e o endereço sem versão passa para 1.0.0.
3. **abra Worker actions da 1.1.0 e clique em Enable version** → ela volta a responder no próprio endereço e, por ser a mais nova, também no endereço sem versão.
4. **abra Worker actions da 1.1.0 e clique em Disable version enquanto a API falha** → o motivo aparece acima da lista, com o foco nele, e a versão continua como estava. Na tentativa seguinte, o aviso some.
5. **abra Worker actions da 1.0.0, clique em Delete version e confirme enquanto a API falha** → a confirmação continua aberta e diz o motivo, com o foco nele; nada é apagado.
6. **desabilite a 1.1.0 e abra Worker actions da 1.0.0, a única habilitada, e clique em Disable version** → aparece uma confirmação dizendo que o endereço do app para de responder; Cancel mantém a 1.0.0 habilitada e confirmar desabilita, e o endereço sem versão responde 404.

## Expected result

A versão desabilitada não responde em endereço nenhum, e volta a responder quando é habilitada.
