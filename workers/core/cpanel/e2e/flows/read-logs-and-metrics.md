---
id: read-logs-and-metrics
name: Ler os logs e as métricas de um app
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Sessão aberta com a chave root
  - Um app que responde bem em `/` e falha em `/fail`, e outro app sem nenhuma visita
goal: "Achar as visitas de um app, com e sem erro, e entender uma falha."
start: "Um app que responde bem em `/` e falha em `/fail`, e outro app sem nenhuma visita."
result: "Logs e Observabilidade contam as mesmas visitas, só do app escolhido, e a tela diz se está carregando, se deu erro ou se o dado é velho."
files:
  - workers/core/cpanel/src/main.tsx
  - workers/core/cpanel/src/components/first-load-error.tsx
  - workers/core/cpanel/src/components/live-state.tsx
  - workers/core/cpanel/src/components/metric-card.tsx
  - workers/core/cpanel/src/components/overview.tsx
  - workers/core/cpanel/src/lib/api.ts
  - workers/core/cpanel/src/lib/live-query.ts
  - workers/core/cpanel/src/lib/overview.ts
surfaces:
  - "operation:GET /api/admin/workers"
  - "operation:GET /api/admin/observability/events"
  - "operation:GET /api/admin/observability/series"
---

## User goal

Achar as visitas de um app, com e sem erro, e entender uma falha.

## Steps (each step is a UI ACTION + the expected result)

1. **visite o app três vezes em `/` e uma vez em `/fail`** → três respostas 200 e uma 500.
2. No entry point, **abra Workers, expanda o app e escolha View logs em Worker actions** → a lista mostra as quatro visitas: três `ok` e uma `http_5xx`.
3. **clique na linha da visita com falha** → Event details mostra o status 500, o método GET e o caminho `/fail`.
4. **feche os detalhes e escolha Error no filtro de níveis** → a visita com falha continua e as três boas somem.
5. **busque um texto que não existe** → aparece `No events match the current filters.`; ao limpar a busca, a visita com falha volta.
6. **clique na aba Observability** → Requests mostra 4 e Errors mostra 1.
7. **volte a Workers e abra Observability e depois Logs do app sem visitas** → enquanto a resposta não chega, as duas telas mostram que estão carregando; depois Requests e Errors mostram 0, e os logs mostram a mensagem de lista vazia.
8. **abra Observability e depois Logs de um app enquanto a API de observabilidade falha** → o erro aparece e fica na tela, sem voltar ao carregamento a cada tentativa; quando a API responde, os dados tomam o lugar do erro.
9. **com os dados na tela, deixe a API falhar de novo** → os dados ficam, com o aviso `Outdated data. Last update: <data e hora>.`; o aviso não muda nas falhas seguintes e some na primeira resposta boa.
10. **encerre o EdgeR com o console aberto** → a sessão continua, e Logs e Overview mostram os últimos dados com o mesmo aviso.
11. **abra Logs em 390 px de largura** → a busca e o filtro de níveis cabem na tela e funcionam, e a página não rola na horizontal.
12. **abra Logs de um app enquanto a API recebe o pedido e nunca responde** → a tela mostra que está carregando e, 30 s depois do pedido, o erro `No answer from EdgeR after 30 seconds.`; com os dados já na tela, eles ficam, com o aviso de dado velho. Só as leituras têm esse limite.

## Expected result

Logs e Observabilidade contam as mesmas visitas, só do app escolhido, e a lista vazia tem mensagem. A tela sempre diz se está carregando, se deu erro ou se o dado é velho.
