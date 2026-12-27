# Motor workerd (experimental, EDG-152 e EDG-153)

Com `EDGER_JS_RUNTIME=workerd`, uma instalação do EdgeR atende apps feitos para a
Cloudflare Workers: um módulo com `export default { fetch }` e um `wrangler.json`.
Deploy, versões, endereços e segredos são os de sempre. O motor vale para a
instalação inteira, e não para um app; SPA estática e WASM não mudam.

## Variáveis

| Variável | O que faz |
|---|---|
| `EDGER_JS_RUNTIME` | `deno` (padrão; `process`, o valor da imagem, é o mesmo), `bridge` ou `workerd`. Outro valor gera um `warn` e usa o padrão. |
| `EDGER_WORKERD_BIN` | Caminho do binário. Padrão: `workerd` no `PATH`. |

No boot, o EdgeR executa o binário com `--version`, por no máximo 10 s, antes de
escrever qualquer coisa. Se isso falhar, o boot termina com erro. As variáveis
`EDGER_STREAM_DETACH_MAX_BYTES`, `EDGER_STREAM_DETACH_TOTAL_BYTES` e
`EDGER_STREAM_MAX_DURATION_MS` valem como no Deno.

O binário testado no CI é o do pacote npm `@cloudflare/workerd-linux-64`
1.20261223.1 (`workerd 2026-12-23`). A imagem traz o mesmo, em `/usr/local/bin/workerd`.

No chart, use um release só para este motor:

```yaml
runtime:
  jsRuntime: workerd
```

Os apps feitos para o Deno não rodam nele. Não divida o volume com outro release do
EdgeR. O console e o WebIDE são estáticos e funcionam nos dois.

## O pacote

Um ZIP com três arquivos. `manifest.yaml`, com `name`, `version` e o que for do
EdgeR (`hosts`, `timeout`, `memoryMb`, `secrets` e outros):

```yaml
name: contador
version: 1.0.0
```

`wrangler.json`, ou `wrangler.jsonc`, nunca os dois:

```json
{
  "main": "dist/worker.js",
  "compatibility_date": "2026-12-01",
  "no_bundle": true
}
```

`dist/worker.js`, o app já empacotado:

```js
let visitas = 0;

export default {
  async fetch(request) {
    visitas += 1;
    return new Response(`visita ${visitas}`);
  },
};
```

O EdgeR não empacota. Gere o arquivo com `wrangler deploy --dry-run --outdir dist`,
aponte `main` para ele e declare `no_bundle: true`.

Um pacote com `wrangler.json` ou `wrangler.jsonc` é sempre um Worker quando o
manifesto não declara `kind` nem `entrypoint`: um `index.html` na raiz ou o `main`
do `package.json` não mudam isso. Com `kind: static` ou `entrypoint: index.html`
declarado, o app é uma SPA estática, e o `wrangler.json` não é usado.

O workerd nunca lê o `wrangler.json` do app. O EdgeR confere os campos e escreve
outro arquivo, com caminhos absolutos, numa pasta só daquele processo.

| Campo | Regra |
|---|---|
| `main` | Obrigatório. Arquivo dentro da versão, também depois de resolver links. |
| `no_bundle` | Obrigatório, `true`. |
| `compatibility_date` | Obrigatório, `AAAA-MM-DD`. |
| `compatibility_flags`, `vars` | Aceitos. |
| `assets` | `directory` (obrigatório: uma pasta dentro da versão, só com arquivos públicos), `binding`, `html_handling`, `not_found_handling`, `run_worker_first`. |
| `secrets.required` | Nomes de segredos do cofre do EdgeR. |
| `$schema`, `name` | Aceitos, sem efeito. |
| `observability`, `routes`, `route`, `workers_dev`, `preview_urls`, `account_id`, `limits`, `placement` | Ignorados, com um `warn` por versão. |
| `d1_databases`, `kv_namespaces`, `r2_buckets`, `durable_objects`, `migrations`, `queues`, `triggers` | Aceitos em parte: ver "Dados". |
| `workflows` | Recusado: ainda não aceito. |
| Qualquer outro, ou uma chave repetida | Recusado pelo nome. |

Tudo o que está em `assets.directory` é público, arquivos com nome iniciado por
ponto incluídos. Por isso, a raiz da versão é recusada, e também uma pasta que
contém o arquivo `main`, o `wrangler.json` (ou `.jsonc`) ou o manifesto, direto ou
por um link. Separe os arquivos públicos numa pasta, como `public` ou `dist/client`.

O manifesto também é conferido: `allowNet`, `egress.enabled`, `sse` e um `kind` JS
diferente de `fetch` são recusados, porque este motor ainda não os aplica. Um app
com banco gerenciado não inicia.

A mesma conferência ocorre em três momentos:

- no install, com 400 `DEPLOY_INVALID_PACKAGE` e sem gravar nada;
- no boot, que deixa a versão de fora com um `warn`, e no rescan, que recusa o conjunto;
- antes de cada processo, com `WORKERD_CONFIG_INVALID`.

Enquanto o `release` de uma versão não rodou, um arquivo que falta não é erro. Os
valores são conferidos mesmo assim. Um envio pela rota `files` não é conferido até
o processo seguinte.

## Variáveis e segredos do app

`env` do manifesto vira `vars` e vence uma variável de mesmo nome do app. Os
segredos vêm do cofre e podem ser declarados em `secrets:` do manifesto ou em
`secrets.required`. Se os dois existirem, têm de citar os mesmos nomes. Um segredo
que falta no cofre gera um `warn`, e o app inicia sem ele.

O valor de um segredo só existe no ambiente do processo. Por isso, um nome que o
próprio processo lê é reservado e recusado: `PATH`, `HTTPS_PROXY`, `SSL_CERT_FILE`,
`LANG`, os que começam por `LD_`, `LC_`, `OPENSSL_`, `OTEL_`, `KJ_`, `SIMDUTF_`,
`WORKERD_` e outros. Basta usar outro nome, como `COLETOR_URL` no lugar de
`OTEL_EXPORTER_OTLP_ENDPOINT`. Uma variável (`vars` ou `env`) não vai para o
ambiente do processo e pode ter qualquer um desses nomes. Nada do ambiente do EdgeR
chega ao app.

A troca de nomes pela rota `files`, no `wrangler.json` ou no `secrets:` do
manifesto, vale depois de um recycle.

## Dados

Um app pode guardar dados e trabalhar sem visitas:

| Campo | Subcampos aceitos |
|---|---|
| `d1_databases` | `binding`, `database_id`; `database_name` e `migrations_dir` sem efeito |
| `kv_namespaces` | `binding`, `id` |
| `r2_buckets` | `binding`, `bucket_name` |
| `durable_objects.bindings` | `name`, `class_name` |
| `migrations` | `tag`, `new_sqlite_classes`, `new_classes`, `renamed_classes` (`from`, `to`), `deleted_classes` |
| `queues.producers` | `binding`, `queue` |
| `queues.consumers` | `queue`, `max_batch_size`, `max_batch_timeout`, `max_retries`, `retry_delay`, `max_concurrency`, `dead_letter_queue` |
| `triggers` | `crons`, até 32 |

Qualquer outro é recusado pelo nome, como `script_name`, `environment`, `remote`,
`preview_database_id` e `jurisdiction`. O nome de uma classe só tem letras ASCII,
dígitos, `_` e `$`. Dois bindings, variáveis ou segredos não podem ter o mesmo nome.

O EdgeR **não aplica** as migrações do D1: com `migrations_dir`, sai um `warn` por
versão, e o app tem de criar as próprias tabelas.

Os dados ficam em `<primeira raiz de workers>/.edger/workerd-data/<app>/`, numa
pasta 0700 por app, dividida entre as versões. Quando a primeira raiz é ela mesma um
app, o `.edger` fica ao lado dela. Os ids valem só dentro do app: dois apps com o
mesmo `database_id` não enxergam os dados um do outro. No mesmo app:

- mudar `database_id`, `id` ou `bucket_name` abre um armazenamento vazio. O anterior
  continua no disco, e volta quando o id volta;
- mudar o `name` do `wrangler.json` ou o `database_name` não muda nada;
- renomear uma classe de Durable Object exige `renamed_classes`; sem ele, os objetos
  começam vazios.

### Uma versão por vez

Só a versão padrão abre os dados, no EdgeR que é o líder. Outra versão que guarda
dados (`@versão`, peso de rollout, `staged`) responde 409 `WORKERD_DATA_OTHER_VERSION`
e não inicia processo. Por isso, um `healthCheck` com `mode: on-deploy`, que roda antes de a
versão ser a padrão, é recusado no install; use `manual`.

Nunca há dois processos com a pasta aberta: cada um inicia com uma trava, que o
sistema solta quando ele termina, mesmo que o EdgeR já tenha morrido. O volume
precisa aceitar `flock`; sem ele, um app com dados não inicia.

Numa troca (promote, rollback, recycle, install com `force`), há uma parada curta:

1. o processo antigo deixa de receber visitas;
2. ele termina as que tem, em até 10 s;
3. recebe SIGTERM e, 1 s depois, SIGKILL;
4. o novo abre os dados.

As visitas que chegam nesse intervalo esperam, até o `timeout` delas. Depois disso
respondem 503 `WORKERD_DATA_BUSY`, com `Retry-After: 5`. Num teste com
100 trocas e visitas curtas (build de debug, disco local), a parada mediana ficou perto
de 0,1 s, e a maior, com a máquina ocupada, em 1,8 s.

O que roda sem visita é cortado no passo 3 e recomeça no processo novo: um alarme,
um lote de fila ou um cron em andamento é executado outra vez. Escreva esses
handlers de modo que repetir não faça mal, como na Cloudflare.

Na troca entre dois EdgeR no mesmo volume, o que está em espera não abre dados, mesmo
que ninguém os use: as visitas a esses apps esperam e recebem o mesmo 503. O que deixa
de ser líder solta os dados na hora.

### Sem visitas

Um app com Durable Object, consumidor de fila ou cron tem sempre um processo, na
versão padrão, mesmo sem `minProcesses`. Ele não sai por `ttl` e volta em cerca de um
segundo quando morre. Se morrer várias vezes seguidas, a espera dobra até 1 min. Quando
é o EdgeR que o fecha, como num recycle, o próximo inicia na hora.

O que limita um cálculo sem pausa depende de quem o pediu:

- **Uma visita** pode ocupar o processo até o `timeout` dela (30 s, se o manifesto não
  disser outro).
- **Um alarme, um lote de fila ou um cron** não tem `timeout`: pode ocupar o processo por
  até 5 s. O mesmo vale para o que uma visita deixa em `waitUntil` depois da resposta.

Para isso, o EdgeR pergunta a cada 30 s se esse processo ainda responde, e o mata quando
não há resposta em 5 s, com um `warn` que diz o app e a versão. Só pergunta quando não há
visita aberta, e uma visita que começa durante a pergunta a anula. Então um laço é
cortado:

- sem visitas, em até 35 s;
- com visitas chegando, quando a primeira delas que o encontrou esgota o `timeout` e mais
  5 s passam sem resposta: também 35 s, com o `timeout` padrão. Uma visita que desiste
  antes adianta esse prazo.

Uma resposta grande que o cliente parou de ler também é uma visita aberta. Enquanto ela
durar, e se não houver outra, o laço não é cortado.

O laço roda outra vez no processo seguinte, então a espera começa em 10 s e dobra até 20
vezes o tempo que o laço ocupou. Se ele foi achado sem visita, a pergunta passa a ser
feita a cada segundo, durante uma hora. Assim, um laço que sempre volta fica com cerca de
5% de um núcleo, depois dos primeiros minutos. Nesse intervalo os crons, alarmes e filas
do app esperam.

Os 5% valem para um app sem visitas. Uma visita inicia o processo na hora, sem a espera, e
o laço recomeça. Com visitas chegando sempre, o app em laço ocupa quase um núcleo e
responde pouco, até ser corrigido ou desligado. Os outros apps continuam isolados dele.

Para acabar com a espera de um app já corrigido, basta instalar ou enviar os arquivos da
versão, fazer um recycle ou um enable dela: a conta das falhas volta a zero, e o processo
inicia na hora.

`triggers.crons` usa o dialeto da Cloudflare, em UTC, com os dias da semana de 1
(domingo) a 7. Uma expressão inválida é recusada. O workerd guarda na pasta o que já
rodou, então uma troca não repete um horário que terminou. Um horário que passou com o
app parado roda uma vez no início seguinte. `EDGER_CRON_ENABLED=false` desliga esses
crons também. O `cron[]` do manifesto não muda.

### O que não há

- **Backup.** O export de estado não leva os dados: `edger-state.json` diz
  `"workerdData": "excluded"`, e sai um `warn` no log.
- **Limite de disco.** Um app pode encher o volume. Acompanhe
  `edger_workerd_data_bytes{worker,namespace}` em `/metrics`, medido no máximo uma vez
  por minuto.
- **Rota para apagar.** Apagar o app não apaga os dados: a resposta do delete da última
  versão traz `"data": "kept"`. Os dados ficam com o nome do app: quem instalar esse
  nome depois os encontra, inclusive com outra chave de API, como já ocorre com os
  segredos. Para apagar, remova a pasta com o app fora do ar.

## Processos, prazo e memória

- Há um processo por versão. `maxProcesses` é o número de visitas ao mesmo tempo,
  e não de processos; `minProcesses` é o de vagas prontas. Sem `maxProcesses` (nem
  `concurrency`) no manifesto valem 32, e não 1 como no Deno. O valor em vigor
  aparece em `/metrics/stats` e no console.
- O processo começa na primeira visita, ou no prewarm, e termina quando a última
  vaga sai (`ttl`, 5 min quando o manifesto não o declara). Com `ttl: 0`, cada visita
  tem a sua vaga, e o processo não fica à espera da próxima.
- As visitas que esperam o mesmo início recebem o mesmo erro quando ele falha, e o
  disjuntor conta uma falha. A visita seguinte tenta de novo.
- Depois de um recycle, disable ou troca de arquivos, nenhuma visita nova entra no
  processo antigo. Ele termina as visitas em curso e sai.
- `timeout` vale até a resposta começar e entre dois pedaços do corpo;
  `streamTimeout`, para a resposta inteira. No fim do prazo a conexão da visita é
  fechada, e o app recebe o `abort`.
- Depois disso, ou quando o cliente sai, o EdgeR pergunta se o processo ainda
  responde, uma pergunta por vez para o processo inteiro. Uma resposta em até 5 s
  encerra a dúvida: um cálculo de alguns segundos não derruba as outras visitas.
  Sem resposta em 5 s, ele é morto, e as outras visitas dele falham com
  `WORKERD_IO`; um `GET` é tentado de novo. Uma visita que chega durante a pergunta
  espera o fim dela, além do próprio `timeout`.
- `memoryMb` vale para o processo inteiro, com todas as visitas da versão. O
  workerd parado já ocupa dezenas de MB.
- O processo termina com o EdgeR, também quando o EdgeR é morto (só no Linux). Um
  processo do Deno em laço fica vivo nesse segundo caso; o do workerd, não.

## Limites

- Experimental.
- `request.url` começa sempre com `http://`, mesmo quando o visitante usa HTTPS. O
  esquema original está em `X-Forwarded-Proto`.
- Não há saída de rede controlada: o app alcança qualquer endereço público. O
  próprio workerd recusa endereços privados e de loopback.
- Não há `workflows` nem banco gerenciado. Os limites dos dados estão em "O que não há".
- O trabalho de `waitUntil` que ainda não terminou se perde quando o processo sai.
- A Cache API não tem limite próprio. Ela grava na pasta do processo e se perde com
  ele; num app com dados, grava na pasta dos dados e fica.

## Testes

`EDGER_WORKERD_BIN=<binário> cargo test -p edger-orchestrator --test workerd_e2e --test workerd_data_e2e -- --ignored`,
ou `scripts/real-tests.sh workerd`. As recusas não precisam do binário:
`edger-isolation/tests/workerd_config.rs` e `edger-orchestrator/tests/workerd_install.rs`.
