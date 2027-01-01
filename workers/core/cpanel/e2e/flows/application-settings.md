---
id: application-settings
name: Configurações de uma aplicação
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Sessão aberta com a chave root
  - Um app com as versões 1.0.0 (no ar) e 1.1.0, uma tarefa `@every 1m` no manifesto e um segredo, sem roteamento ligado
goal: "Ver o que a instalação permite ao app, ler as tarefas do manifesto e tirar o app do ar, colocá-lo de volta ou apagá-lo pela tela de Configurações."
start: "Um app com duas versões, a 1.0.0 no ar, com uma tarefa agendada no manifesto, na tela do app."
result: "A tela mostra o endereço e os limites, diz as tarefas em palavras com a próxima execução, e as duas ações de risco funcionam: o app sai do ar, volta pelo histórico e, apagado, some da lista."
files:
  - workers/core/cpanel/src/components/app-settings.tsx
  - workers/core/cpanel/src/lib/settings.ts
  - workers/core/cpanel/src/lib/api.ts
  - workers/core/cpanel/src/lib/i18n.tsx
surfaces:
  - "operation:GET /api/admin/workers"
  - "operation:GET /api/admin/cron/jobs"
  - "operation:GET /api/admin/workers/{name}/deployments"
  - "operation:POST /api/admin/workers/{name}/disable"
  - "operation:POST /api/admin/workers/{name}/enable"
  - "operation:DELETE /api/admin/workers/{name}"
---

## User goal

Ver o que a instalação permite ao app, ler as tarefas que o manifesto agenda,
e tirar o app do ar, colocá-lo de volta ou apagá-lo pela tela de Configurações.

## Steps (each step is a UI ACTION + the expected result)

1. **abra a aba Settings do app** (a instalação tem os dois roteamentos
   desligados) → a aba existe e está aberta; dentro dela há os cartões
   "General", "Scheduled tasks" e "Danger zone", e não há cartão de política
   de roteamento nenhum.
2. **leia o cartão General** → a linha "Address" traz o endereço do app, e as linhas "Memory per process", "Max visit time" e "Versions kept" (5) dizem o que a
   instalação dá ao app (o servidor manda os três valores; a linha que ele não
   manda não aparece, como prova o teste de unidade).
3. **leia o cartão Scheduled tasks** → a tarefa do manifesto está dita em
   palavras ("Every 1 minute"), com o caminho `/tick` em monoespaçado e a
   próxima execução ("Next:").
4. **clique em "Take off the air" e confirme** → a linha tem a nota de que o
   endereço para de responder e nada é apagado; a confirmação mostra o
   endereço, diz que as tarefas agendadas param junto, e o botão repete a
   ação. Confirmado, o app responde 404 no endereço sem versão, a linha vira
   "Put on the air" com a versão que o histórico aponta, e o cartão de
   tarefas diz que nenhuma versão está no ar: o trabalho agendado parou junto.
5. **clique em "Put on the air" e confirme** → a confirmação nomeia a
   1.0.0, a versão que estava no ar, e não a 1.1.0, que é mais nova; o app volta a responder no endereço sem
   versão, e a tarefa agendada volta ao cartão.
6. **na linha "Delete application", clique em "Delete", digite `shop` e
   confirme** → a confirmação diz que as cópias dos dados ficam no servidor, e
   o botão fica desabilitado até o texto ser exatamente o nome do app; Enter no
   campo confirma como o botão. Confirmado, a lista de Applications abre com
   "shop was deleted.", sem o app, e o endereço responde 404. Instalar o mesmo
   nome depois não traz o segredo antigo. Se algo do app não sair, a confirmação
   fica aberta, diz o que ficou e oferece "Try again" (teste de unidade).

## Expected result

A tela mostra o endereço e os limites, diz as tarefas em palavras com a
próxima execução, e as duas ações de risco funcionam: o app sai do ar, volta
pelo histórico e, apagado, some da lista.
