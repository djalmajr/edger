---
id: permissions-by-profile
name: Ver e fazer só o que o perfil permite
profiles:
  - root
  - usuário operador
  - chave restrita a um app
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Um app `shop` com as versões 1.0.0 e 1.1.0 e um app `blog`
  - Uma chave de API com `workers:read`, `workers:toggle` e `workers:install`, restrita ao app `shop`
goal: "Dar a cada pessoa ou automação só o acesso necessário, sem depender do que a tela esconde."
start: "Dois apps e uma chave de API restrita a um deles."
result: "Cada perfil vê e faz só o que recebeu, e a API recusa com a mesma credencial o que a tela esconde."
files:
  - workers/core/cpanel/src/main.tsx
  - workers/core/cpanel/src/components/api-keys.tsx
  - workers/core/cpanel/src/components/confirm-dialog.tsx
  - workers/core/cpanel/src/components/console-settings.tsx
  - workers/core/cpanel/src/components/console-users.tsx
  - workers/core/cpanel/src/components/login.tsx
  - workers/core/cpanel/src/components/overview.tsx
  - workers/core/cpanel/src/components/password-change.tsx
  - workers/core/cpanel/src/components/scope-error.tsx
  - workers/core/cpanel/src/lib/api.ts
  - workers/core/cpanel/src/lib/live-query.ts
  - workers/core/cpanel/src/lib/overview.ts
  - workers/core/cpanel/src/lib/scope.ts
surfaces:
  - "operation:GET /api/admin/workers"
  - "operation:GET /api/admin/workers/error-summary"
  - "operation:POST /api/admin/workers/{name}/disable"
  - "operation:POST /api/admin/workers/{name}/enable"
  - "operation:GET /api/admin/users"
  - "operation:POST /api/admin/users"
  - "operation:POST /api/admin/login"
  - "operation:POST /api/admin/logout"
  - "operation:POST /api/admin/me/password"
  - "operation:GET /api/admin/keys"
  - "operation:POST /api/admin/keys"
  - "operation:PATCH /api/admin/users/{id}"
  - "operation:DELETE /api/admin/keys/{id}"
  - "operation:POST /api/admin/keys/{id}/rotate"
  - "operation:GET /api/admin/settings"
---

## User goal

Dar a cada pessoa ou automação só o acesso necessário, sem depender do que a tela esconde.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **entre com a chave root, abra Applications e Worker actions da 1.0.0 de `shop` na tela do app** → todas as seções aparecem (o primeiro bloco sem rótulo, depois Access e System), com Publish app na lista, Publish e Open na barra do cabeçalho da tela do app, e todas as ações no menu: Open this version, Observability, View logs, Disable version, Delete version.
2. **abra Users, clique em New user, marque no formulário as caixas `View` e `Enable and disable` do grupo `Applications` (EDG-221: as caixas têm nome, e o código aparece ao passar o cursor) e crie `operator-01`** → a tela do formulário não tem campo de senha e diz que o EdgeR gera uma senha temporária; ao criar, uma tela mostra a senha gerada uma única vez, com botão de copiar e Concluir; o usuário aparece na lista como Active; na linha da conta root os quatro ícones de ação ficam lá, desligados, cada um dizendo `The root account cannot be changed here.`; depois saia.
3. **entre como `operator-01` com a senha lida daquela tela** → o console exige uma senha nova antes de mostrar qualquer dado, e abre depois da troca.
4. **abra Overview** → aparecem Apps, Worker versions, Access context e a lista de workers só com o nome; não há erro, e o que depende de `observability:read` (requisições, processos, saúde, atividade recente) não aparece nem é lido. Quando um app que não inicia recebe uma visita e a 1.0.0 de `blog` é desabilitada, Needs attention mostra os dois, com o código do erro, e o clique leva a Applications; sem itens, o bloco não aparece. Depois, habilite de novo a versão de `blog` e apague o app que não inicia.
5. **abra Applications, entre na tela de `shop` e abra Worker actions da 1.0.0** → só Overview e Applications existem no menu, não há Publish app na lista nem Publish na barra do cabeçalho, e o menu da versão só tem Open this version e Disable version.
6. **clique em Disable version** → o menu da versão passa a mostrar Enable version, com Open this version desabilitado e o motivo, e a versão deixa de responder.
7. **chame a API com a sessão do operador para publicar, trocar a padrão, apagar, ler eventos, chaves e usuários** → todas as chamadas recebem 403 e nada muda; depois saia.
8. **entre com a chave restrita e abra Applications** → só `shop` aparece na lista, e só Overview e Applications no menu.
9. **habilite a 1.0.0 de `shop`** → ela volta a responder.
10. **chame a API com a chave restrita para mexer em `blog`, publicar outro app, trocar a padrão e ler chaves** → `blog` responde 404, como um app que não existe, as outras recebem 403, e nada muda.
11. **com a mesma chave, abra pela URL Observability, Logs, API Keys e as telas Observability, Logs e Files de `shop`** → cada uma diz só `This account does not have the "<nome da permissão>" (<permissão>) permission. An administrator can grant it.` — o nome e o código da permissão (EDG-221) —, sem erro nem número, e não pede o dado à API; `shop` não tem as abas Files, Observability e Logs.
12. **entre com a chave root, abra API Keys, Users e Settings, e clique em Refresh enquanto a API falha** → cada tela mantém os dados, com o aviso `Outdated data. Last update: <data e hora>.` e o botão Try again; quando a API volta, Try again tira o aviso. Sem dados na tela, aparece o erro com o mesmo botão. A sessão continua.
13. **em API Keys, clique em Delete numa chave e confirme enquanto a API falha** → a confirmação continua aberta e diz, com o foco na mensagem, se a chave continua valendo, se parou de valer ou se não dá para saber, com o motivo. Enquanto o pedido corre, a confirmação não fecha. Depois, Delete exclui a chave. As outras exclusões, Disable user e Revoke respondem do mesmo jeito.
14. **pela API, crie 16 usuários além do root e, em Users, escolha Rows per page só com o teclado: Enter, seta para baixo e Enter** → a lista tem mais que 15 resultados e mostra o rodapé; a lista abre na opção escolhida, a seta anda e Enter troca o valor; com 30 por página o resultado cabe numa página só e o rodapé continua lá (é a única volta para 15); Escape fecha sem trocar. Uma lista que cabe em 15 não mostra rodapé.
15. **entre com uma chave que só tem `observability:read`** → o console abre; Overview diz só `This account does not have the "View applications" (workers:read) permission. An administrator can grant it.`, Applications não está no menu, Observability funciona, e a lista de apps não é pedida à API.
16. **com a chave root, abra New user e New key e apague Namespaces ou Workers; depois escreva `shop@1.0.0` em Workers** → a tela diz ao lado do formulário o que falta ou o que está errado, e não envia nada; para dar acesso a tudo é preciso escrever `*`. Em Edit user é igual, e Save fica desligado.
17. **entre com uma chave restrita a um namespace sem apps e abra Applications** → a lista diz que a conta não vê nenhum app, e não fala em filtros.
18. **com a chave root, em API Keys, clique em Rotate the secret de uma chave, escolha 7 days e confirme** → o segredo novo aparece uma vez, a linha diz até quando o anterior vale, e a API aceita os dois. Troque de novo com No time → só o segredo mais novo funciona, e a chave mantém nome e permissões.

## Expected result

Cada perfil vê e faz só o que recebeu, e a API recusa com a mesma credencial o que a tela esconde.
