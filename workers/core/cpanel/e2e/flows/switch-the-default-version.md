---
id: switch-the-default-version
name: Trocar a versão padrão e voltar
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Sessão aberta com a chave root
  - Um app com a versão 1.0.0 publicada e o zip da versão 1.1.0
goal: "Escolher qual versão responde no endereço sem versão, e poder voltar atrás."
start: "Um app com a versão 1.0.0 publicada e o zip da versão 1.1.0."
result: "O endereço sem versão segue a escolha a cada troca, e a outra versão continua no endereço com versão."
files:
  - workers/core/cpanel/src/main.tsx
  - workers/core/cpanel/src/components/app-deployments.tsx
  - workers/core/cpanel/src/components/app-frame.tsx
  - workers/core/cpanel/src/components/version-actions.tsx
  - workers/core/cpanel/src/lib/api.ts
  - workers/core/cpanel/src/lib/deployments.ts
  - workers/core/cpanel/src/lib/versions.ts
surfaces:
  - "operation:GET /api/admin/workers"
  - "operation:GET /api/admin/workers/{name}/deployments"
  - "operation:POST /api/admin/workers/install"
  - "operation:POST /api/admin/workers/{name}/promote"
---

## User goal

Escolher qual versão responde no endereço sem versão, e poder voltar atrás.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **abra Applications e clique no nome do app** → a tela Deployments mostra "Live now" com a 1.0.0, que responde no endereço sem versão.
2. **volte a Applications, clique em Publish app, publique a versão 1.1.0 e feche o diálogo** → o diálogo diz que a 1.1.0 está no ar e que a 1.0.0 continua instalada, para voltar; fechar abre a tela Deployments do app, "Live now" com a 1.1.0; a linha da 1.0.0 no histórico oferece "Go back to this one", e o endereço sem versão responde 1.1.0.
3. **clique em Go back to this one na linha da 1.0.0 e confirme** → o aviso diz que shop@1.0.0 é a padrão agora, o endereço sem versão responde 1.0.0, e a 1.1.0 continua no endereço com versão.
4. **na tela Deployments, o card "No ar agora" mostra a 1.0.0 com a linha de quando e por quem ela entrou no ar e oferece Go back to 1.1.0; clique e confirme** → o histórico traz a linha da 1.1.0; o aviso diz que shop@1.1.0 é a padrão agora, 1.1.0 atende de novo o endereço sem versão, e a 1.0.0 continua no endereço com versão.
5. **abra Overview** → "Workers at a glance" e "Health distribution" falam das mesmas versões habilitadas do app, e nenhuma versão desabilitada ou apagada aparece nas duas.

## Expected result

O endereço sem versão segue a escolha a cada troca, e a outra versão continua no endereço com versão.
