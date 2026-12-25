---
id: read-logs-and-metrics
name: Ler os logs e as métricas de um app
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Sessão aberta com a chave root
  - Um app que responde bem em `/` e falha em `/fail`, e outro app sem nenhuma visita
---

## User goal

Achar as visitas de um app, com e sem erro, e entender uma falha.

## Steps (each step is a UI ACTION + the expected result)

1. **visite o app três vezes em `/` e uma vez em `/fail`** → três respostas 200 e uma 500.
2. No entry point, **abra Workers, expanda o app e escolha View logs em Worker actions** → a lista mostra as quatro visitas: três `ok` e uma `http_5xx`.
3. **clique na linha da visita com falha** → Event details mostra o status 500 e o caminho `/fail`.
4. **feche os detalhes e escolha Error no filtro de níveis** → a visita com falha continua e as três boas somem.
5. **busque um texto que não existe** → aparece `No events match the current filters.`; ao limpar a busca, a visita com falha volta.
6. **clique na aba Observability** → Requests mostra 4 e Errors mostra 1.
7. **volte a Workers e abra Observability e depois Logs do app sem visitas** → enquanto a resposta não chega, as duas telas mostram que estão carregando; depois Requests e Errors mostram 0, e os logs mostram a mensagem de lista vazia.

## Expected result

Logs e Observabilidade contam as mesmas visitas, só do app escolhido, e a lista vazia tem mensagem.
