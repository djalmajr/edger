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
result: "Logs, Observabilidade e Metrics contam as mesmas visitas, só do app escolhido, e a tela diz se está carregando, se deu erro ou se o dado é velho."
files:
  - workers/core/cpanel/src/main.tsx
  - workers/core/cpanel/src/components/access-metrics.tsx
  - workers/core/cpanel/src/components/app-deployments.tsx
  - workers/core/cpanel/src/components/app-frame.tsx
  - workers/core/cpanel/src/components/first-load-error.tsx
  - workers/core/cpanel/src/components/live-state.tsx
  - workers/core/cpanel/src/components/metric-card.tsx
  - workers/core/cpanel/src/components/overview.tsx
  - workers/core/cpanel/src/lib/api.ts
  - workers/core/cpanel/src/lib/format.ts
  - workers/core/cpanel/src/lib/live-query.ts
  - workers/core/cpanel/src/lib/overview.ts
  - workers/core/cpanel/src/lib/route.ts
surfaces:
  - "operation:GET /api/admin/workers"
  - "operation:GET /api/admin/workers/{name}/deployments"
  - "operation:GET /api/admin/observability/events"
  - "operation:GET /api/admin/observability/series"
  - "operation:GET /api/admin/observability/access"
---

## User goal

Achar as visitas de um app, com e sem erro, e entender uma falha.

## Steps (each step is a UI ACTION + the expected result)

1. **visite o app três vezes em `/` e uma vez em `/fail`** → três respostas 200 e uma 500.
2. No entry point, **abra Applications, entre na tela do app e escolha View logs em Worker actions** → a lista mostra as quatro visitas: três `ok` e uma `http_5xx`.
3. **clique na linha da visita com falha** → Event details mostra o status 500, o método GET e o caminho `/fail`.
4. **feche os detalhes e escolha Error no filtro de níveis** → a visita com falha continua e as três boas somem.
5. **busque um texto que não existe** → aparece `No events match the current filters.`; ao limpar a busca, a visita com falha volta.
6. **clique na aba Observability** → Requests mostra 4 e Errors mostra 1.
7. **volte a Applications e abra Observability e depois Logs do app sem visitas** → enquanto a resposta não chega, as duas telas mostram que estão carregando; depois Requests e Errors mostram 0, e os logs mostram a mensagem de lista vazia.
8. **abra Observability e depois Logs de um app enquanto a API de observabilidade falha** → o erro aparece e fica na tela, sem voltar ao carregamento a cada tentativa; quando a API responde, os dados tomam o lugar do erro.
9. **com os dados na tela, deixe a API falhar de novo** → os dados ficam, com o aviso `Outdated data. Last update: <data e hora>.`; o aviso não muda nas falhas seguintes e some na primeira resposta boa.
10. **encerre o EdgeR com o console aberto** → a sessão continua, e Logs e Overview mostram os últimos dados com o mesmo aviso.
11. **abra Logs em 390 px de largura** → a busca e o filtro de níveis cabem na tela e funcionam, e a página não rola na horizontal.
12. **abra Logs de um app enquanto a API recebe o pedido e nunca responde** → a tela mostra que está carregando e, 30 s depois do pedido, o erro `No answer from EdgeR after 30 seconds.`; com os dados já na tela, eles ficam, com o aviso de dado velho. Só as leituras têm esse limite.
13. **clique no nome do app na lista de Applications** → abre a tela Deployments do app em `/cpanel/workers/<app>/deployments`, com a versão que atende às visitas e a linha de quando e por quem ela entrou no ar; **clique na aba Metrics** → abre a tela Metrics do app em `/cpanel/workers/<app>/metrics`: os seis cartões (Requests, Unique visitors, Bandwidth, Errors, Time p50, Time p95), o gráfico de pedidos por status, o gráfico do p95 e as listas Pages, Countries, Referrers e Devices. Requests e Errors batem com o que Observabilidade contou para o mesmo app; o número abreviado de um cartão traz o valor exato na dica do mouse e no texto do cartão que o leitor de tela lê.
14. **escolha 7 days** → o endereço passa a ter `?range=7d` e os cartões e gráficos mostram o período novo; abrir o endereço com `?range=30d` já abre nas 30 dias, e um valor que não é um dos três abre no padrão de 24 horas. Com 30 days cada ponto do gráfico é um dia completo: o eixo, a dica e a tabela para leitor de tela dizem o dia do calendário em UTC, sem hora; com horas (24 hours, 7 days) a hora é a do navegador, e a descrição do gráfico diz isso.
15. **abra Metrics pelo menu principal** → a tela dos apps juntos soma todos, e a tabela de apps traz só os que tiveram visitas no período, cada um com as suas; o nome de um app da tabela leva à tela daquele app, e o período escolhido na tela dos apps continua o mesmo no app aberto pela tabela.
16. **leia as notas da tela** → quando a gravação começou depois do início do período, uma nota diz desde quando há números; outra nota diz que visitantes são uma estimativa, que ninguém é identificado, e que o que o proxy respondeu do próprio cache não está contado.
17. **abra Metrics do app sem visitas pelo nome dele em Applications, pela aba Metrics** → a tela mostra que está carregando e depois os cartões em zero e as listas com a mensagem `No visits recorded in this period.`, que não é erro.

## Expected result

Logs, Observabilidade e Metrics contam as mesmas visitas, só do app escolhido, e a lista vazia tem mensagem. A tela sempre diz se está carregando, se deu erro ou se o dado é velho. Com `EDGER_ACCESS_STATS=off`, Metrics diz que a estatística está desligada e qual opção a liga, e nada mais.
