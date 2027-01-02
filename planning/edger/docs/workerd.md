# Motor workerd (experimental, EDG-152, EDG-153, EDG-163 e EDG-165)

Com `EDGER_JS_RUNTIME=workerd`, uma instalação do EdgeR atende apps feitos para a
Cloudflare Workers: um módulo com `export default { fetch }` e um `wrangler.json`.
Deploy, versões, endereços e segredos são os de sempre. O motor vale para a
instalação inteira, e não para um app; SPA estática e WASM não mudam.

## Variáveis

| Variável | O que faz |
|---|---|
| `EDGER_JS_RUNTIME` | `deno` (padrão; `process`, o valor da imagem, é o mesmo), `bridge` ou `workerd`. Outro valor gera um `warn` e usa o padrão. |
| `EDGER_WORKERD_BIN` | Caminho do binário. Padrão: `workerd` no `PATH`. |
| `EDGER_WORKERD_ALLOW_NET` | Os endereços dos apps que não declaram `allowNet` (ver "Rede"). Padrão: nenhum. |
| `EDGER_WEBSOCKET_MAX_CONNECTIONS` | WebSockets abertos na instalação (ver "WebSocket"). Padrão: 1024; `0` não aceita nenhum. |
| `EDGER_WEBSOCKET_MAX_CONNECTIONS_PER_APP` | O mesmo para um app. Padrão: 256. |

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

Se o app usa o plugin da Cloudflare para o Vite, veja "O pacote do `vite build`": o
`wrangler.json` do build vai como está.

Um pacote com `wrangler.json` ou `wrangler.jsonc` na raiz, ou com `wranglerConfig` no
manifesto, é sempre um Worker quando o manifesto não declara `kind` nem `entrypoint`: um `index.html` na raiz ou o `main`
do `package.json` não mudam isso. Com `kind: static` ou `entrypoint: index.html`
declarado, o app é uma SPA estática, e o `wrangler.json` não é usado.

O workerd nunca lê o `wrangler.json` do app. O EdgeR confere os campos e escreve
outro arquivo, com caminhos absolutos, numa pasta só daquele processo.

| Campo | Regra |
|---|---|
| `main` | Obrigatório. Arquivo dentro da versão, também depois de resolver links. Ver "Caminhos". |
| `no_bundle` | Obrigatório, `true`. |
| `compatibility_date` | Obrigatório, `AAAA-MM-DD`. |
| `compatibility_flags`, `vars` | Aceitos. |
| `assets` | `directory` (obrigatório: uma pasta dentro da versão, só com arquivos públicos), `binding`, `html_handling`, `not_found_handling`, `run_worker_first`. |
| `secrets.required` | Nomes de segredos do cofre do EdgeR. |
| `$schema`, `name` | Aceitos, sem efeito. |
| `observability`, `routes`, `route`, `workers_dev`, `preview_urls`, `account_id`, `limits`, `placement` | Ignorados, com um `warn` por versão. |
| `d1_databases`, `kv_namespaces`, `r2_buckets`, `durable_objects`, `migrations`, `queues`, `triggers` | Aceitos em parte: ver "Dados". |
| `configPath`, `userConfigPath`, `topLevelName`, `definedEnvironments`, `targetEnvironment`, `jsx_factory`, `jsx_fragment`, `dev`, `python_modules`, `upload_source_maps`, `minify`, `keep_names`, `tsconfig`, `build`, `send_metrics`, `dependencies_instrumentation`, `keep_vars` | Aceitos, sem efeito e sem `warn`: só dizem como o pacote foi gerado ou como vai para a Cloudflare. O EdgeR não executa o comando de `build`. O valor nunca aparece em log nem em erro. |
| `rules` | Só a forma padrão: `ESModule` para `**/*.js` e `**/*.mjs`. |
| `workflows` | Recusado com conteúdo: ainda não aceito. |
| Qualquer outro com conteúdo, ou uma chave repetida | Recusado pelo nome. |

**Vazio não declara nada.** Um campo ou subcampo que o EdgeR não aceita passa quando o
valor é `null`, `[]`, `{}` ou um objeto só com valores assim, como
`"logfwdr": { "bindings": [] }`. `false`, `0` e `""` são conteúdo e são recusados.

**Caminhos.** `main`, `assets.directory` e `migrations_dir` são relativos à pasta do
arquivo de configuração. `..` vale enquanto o caminho fica dentro da versão. O EdgeR
confere o texto e depois o destino dos links. Um caminho absoluto é recusado.

Tudo o que está em `assets.directory` é público, arquivos com nome iniciado por
ponto incluídos. Por isso, a raiz da versão é recusada, e também uma pasta que
contém o arquivo `main`, o `wrangler.json` (ou `.jsonc`), onde ele estiver, ou o
manifesto, direto ou por um link. Separe os arquivos públicos numa pasta, como `public` ou `dist/client`.

O manifesto também é conferido: `egress.enabled`, `sse` e um `kind` JS
diferente de `fetch` são recusados, porque este motor ainda não os aplica. Um app
com banco gerenciado não inicia.

A mesma conferência ocorre em três momentos:

- no install, com 400 `DEPLOY_INVALID_PACKAGE` e sem gravar nada;
- no boot, que deixa a versão de fora com um `warn`, e no rescan, que recusa o conjunto;
- antes de cada processo, com `WORKERD_CONFIG_INVALID`.

Enquanto o `release` de uma versão não rodou, um arquivo que falta não é erro. Os
valores são conferidos mesmo assim. Um envio pela rota `files` não é recusado: o
processo seguinte é que confere o que ficou no disco.

## O pacote do `vite build`

O plugin da Cloudflare para o Vite deixa o servidor em `dist/server`, com um
`wrangler.json` próprio, e os arquivos públicos em `dist/client`. Acrescente o manifesto e
as migrações, sem mudar o que o build escreveu:

```
manifest.yaml
migrations/0001_inicio.sql
dist/client/assets/app-5e6f.css
dist/server/index.js
dist/server/assets/api-1a2b.js
dist/server/wrangler.json
```

O manifesto diz onde está a configuração:

```yaml
name: loja
version: 1.0.0
wranglerConfig: dist/server/wrangler.json
```

Um `dist/server/wrangler.json` do build, encurtado:

```json
{
  "configPath": "/pasta/do/build/wrangler.jsonc",
  "topLevelName": "loja",
  "rules": [{ "type": "ESModule", "globs": ["**/*.js", "**/*.mjs"] }],
  "main": "index.js",
  "compatibility_date": "2026-12-01",
  "no_bundle": true,
  "assets": { "directory": "../client" },
  "triggers": { "crons": ["0 3 * * *"] },
  "r2_buckets": [{ "binding": "ARQUIVOS", "bucket_name": "loja" }],
  "d1_databases": [{
    "binding": "DB",
    "database_name": "loja",
    "migrations_dir": "../../migrations"
  }],
  "workflows": [],
  "services": []
}
```

- **`wranglerConfig`** é um caminho relativo, dentro da versão, até um arquivo chamado
  `wrangler.json` ou `wrangler.jsonc`. Um link no lugar do arquivo é recusado. Com o campo, o
  arquivo da raiz não é lido, nem quando o declarado não existe: a versão é recusada. Os
  outros motores não olham para este campo.
- **`database_id` pode faltar,** como no exemplo. Vale então o nome do `binding`: ver
  "Um armazenamento sem id".
- **Mudar `wranglerConfig`,** ou o conteúdo do arquivo, pela rota `files` vale no processo
  seguinte. Faça um recycle para valer na hora.

### IA e e-mail: `ai` e `send_email`

Os dois são serviços da Cloudflare, e não do workerd. O EdgeR não os tem nem vai ter: o app
os chama por HTTP. Com conteúdo, o install responde 400 `DEPLOY_INVALID_PACKAGE` com o nome do
campo.

**No código,** use o binding quando ele existir e a API do serviço quando não. Assim o mesmo
código roda na Cloudflare e no EdgeR:

```js
async function enviar(env, mensagem) {
  if (env.EMAIL) return env.EMAIL.send(mensagem);
  const resposta = await fetch(env.EMAIL_URL, {
    method: "POST",
    headers: { authorization: `Bearer ${env.EMAIL_TOKEN}`, "content-type": "application/json" },
    body: JSON.stringify(mensagem),
  });
  if (!resposta.ok) throw new Error(`e-mail: ${resposta.status}`);
}
```

A chave vem do cofre (`secrets:`), e o endereço, de `vars` ou do `env:` do manifesto. O corpo
do pedido é o do serviço que você usa. Vale o mesmo para a IA, e para um bucket do R2 que
fica na Cloudflare, pela API compatível com S3.

**No pacote,** tire os dois campos. No `wrangler.jsonc` do app, e não no arquivo do build, crie
um ambiente sem eles. `ai`, `send_email`, `vars` e os bindings não passam do topo para um
ambiente: repita nele os que o app usa.

```jsonc
{
  "ai": { "binding": "AI" },
  "send_email": [{ "name": "EMAIL" }],
  "env": {
    "edger": {
      "d1_databases": [{
        "binding": "DB",
        "database_id": "principal",
        "migrations_dir": "migrations"
      }],
      "r2_buckets": [{ "binding": "ARQUIVOS", "bucket_name": "loja" }]
    }
  }
}
```

Gere com `CLOUDFLARE_ENV=edger vite build`. Se o app só roda no EdgeR, basta apagar os dois
campos e gerar de novo.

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
| `d1_databases` | `binding`, `database_id` (opcional), `migrations_dir`, `migrations_table`; `database_name` sem efeito |
| `kv_namespaces` | `binding`, `id` (opcional) |
| `r2_buckets` | `binding`, `bucket_name` (opcional) |
| `durable_objects.bindings` | `name`, `class_name` |
| `migrations` | `tag`, `new_sqlite_classes`, `new_classes`, `renamed_classes` (`from`, `to`), `deleted_classes` |
| `queues.producers` | `binding`, `queue` |
| `queues.consumers` | `queue`, `max_batch_size`, `max_batch_timeout`, `max_retries`, `retry_delay`, `max_concurrency`, `dead_letter_queue` |
| `triggers` | `crons`, até 32 |

Qualquer outro é recusado pelo nome, como `script_name`, `environment`, `remote`,
`preview_database_id` e `jurisdiction`. O nome de uma classe só tem letras ASCII,
dígitos, `_` e `$`. Dois bindings, variáveis ou segredos não podem ter o mesmo nome.

As migrações do D1 são aplicadas quando há `migrations_dir`: ver "Migrações do D1".

Os dados ficam em `<primeira raiz de workers>/.edger/workerd-data/<app>/`, numa
pasta 0700 por app, dividida entre as versões. Quando a primeira raiz é ela mesma um
app, o `.edger` fica ao lado dela. Os ids valem só dentro do app: dois apps com o
mesmo `database_id` não enxergam os dados um do outro. No mesmo app:

- mudar `database_id`, `id` ou `bucket_name` abre um armazenamento vazio. O anterior
  continua no disco, e volta quando o id volta;
- mudar o `name` do `wrangler.json` ou o `database_name` não muda nada;
- renomear uma classe de Durable Object exige `renamed_classes`; sem ele, os objetos
  começam vazios.

### Um armazenamento sem id

Sem `database_id`, `id` ou `bucket_name`, o EdgeR usa o nome do `binding` como id, como o
workerd e o `wrangler dev`. O `database_name` não conta.

**Declarar depois um id diferente do `binding` abre um armazenamento vazio.** Os dados
antigos continuam na pasta e voltam quando o id sai. Para declarar um id e manter os dados,
use o próprio nome do `binding`:

```json
"d1_databases": [{ "binding": "DB", "database_id": "DB" }]
```

Mudar o nome de um `binding` sem id também abre um vazio. Para renomeá-lo, declare como id o
nome antigo.

Um `binding` sem id não pode ter o nome que é o id declarado de outro do mesmo tipo: os dois
abririam os mesmos dados sem querer. O pacote é recusado, com o nome dos dois. Um id vazio
(`""`) também é recusado.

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
que ninguém os use. Com o motor `workerd`, a instância que espera encaminha as
visitas de um app que guarda dados ao que lidera, por um soquete Unix
(`leader.sock`, modo 0600) ao lado da trava do líder: a visita espera só a troca
dos dados, e um app sem dados continua respondendo na própria instância. Sem o
soquete, ou com uma conexão recusada, a visita espera como antes e recebe o
mesmo 503. Se o líder pode ter executado a visita e não responde, a resposta é
`502` com o código `WORKERD_LEADER_LOST`, e a visita não é enviada de novo;
WebSocket não é encaminhado. O soquete só nasce depois que a instância passa
a liderar, e sai antes da trava, atendendo o que já estava na fila. As visitas
em curso terminam depois de a trava sair, dentro do mesmo limite de drenagem. O endereço do
visitante viaja num cabeçalho privado do soquete, nunca por
`X-Forwarded-For`, e o cabeçalho privado de "não executou" só nasce no
próprio líder: um app não consegue forjá-lo. O que deixa de ser líder solta
os dados na hora.

### Migrações do D1

```json
"d1_databases": [{
  "binding": "DB",
  "database_id": "principal",
  "migrations_dir": "migrations"
}]
```

O EdgeR aplica os arquivos `*.sql` da pasta que ainda não estão na tabela de controle
(`d1_migrations`, ou o nome em `migrations_table`), com as mesmas colunas do Wrangler:
`id`, `name` e `applied_at`. Sem `migrations_dir`, nada é aplicado, nem com uma pasta
`migrations` no pacote.

- **Quando.** No início do processo da versão padrão, antes de qualquer visita, cron,
  fila ou alarme. O install e o promote não esperam por elas. Outra versão nunca as
  aplica. Sem arquivo pendente, o início só lê um arquivo pequeno a mais.
- **Ordem.** Pelo nome. O Wrangler usa o número do começo; quando as duas ordens não são
  a mesma, como em `10_b.sql` e `9_a.sql`, o pacote é recusado. Use `0009` e `0010`.
- **Cada arquivo é uma transação,** com a linha dele na tabela de controle: valem os dois
  ou nenhum, qualquer que seja o número de instruções, também se o processo ou o EdgeR for morto no meio. `BEGIN`, `COMMIT` e
  `VACUUM` são recusados pelo próprio D1. Dentro de uma transação,
  `PRAGMA foreign_keys = OFF` não tem efeito; use `PRAGMA defer_foreign_keys = ON`.
- **O que é recusado no install:** uma pasta fora da versão ou dentro de
  `assets.directory`, que é público, também por link, um arquivo que não é UTF-8,
  tem um caractere NUL ou passa de 10 MiB. Um comando SQL sozinho pode ter até 100 KB,
  como na Cloudflare; o arquivo pode ter mais. `migrations_pattern` não é aceito.
- **Mudar um arquivo já aplicado não faz nada.** Crie outro.

**Se uma falhar,** a versão não inicia: as visitas recebem 503
`WORKERD_MIGRATION_FAILED`, e o log do EdgeR tem o arquivo e o erro do SQLite. Os
arquivos anteriores a ele ficam aplicados. O EdgeR tenta de novo depois de 1 s, e a espera
dobra a cada falha, até 1 min (ou 20 vezes o que a tentativa demorou). Para sair disso:

- volte para a versão anterior, que atende na hora, se ela funciona com o banco como está; ou
- corrija o arquivo pela rota `files`. A espera acaba, e a aplicação continua dali.

**Uma migração longa** não depende do `timeout` do app. O limite é de 10 min para todos os
arquivos de um início. Uma visita espera por ela até 5 s, contados depois que a versão
anterior solta os dados, ou o `timeout`, e recebe 503
`WORKERD_DATA_BUSY` com `Retry-After: 5`. Um promote de outra versão, ou o fim do EdgeR,
a interrompe: o arquivo em curso é desfeito e começa de novo na próxima vez.

O evento `workerd.migrations` diz a versão, quantos arquivos e quanto tempo.

### Cópia, restauração e exclusão

Todas estas rotas aceitam só o root, com a chave dele. Uma cópia, restauração ou exclusão
roda por vez na instância; outra recebe 409 `WORKERD_DATA_OPERATION_IN_PROGRESS`. Com outro motor, a
resposta é 503 `WORKERD_DATA_UNAVAILABLE`.

**Copiar**, com o app no ar:

```sh
curl -X POST -H "Authorization: Bearer $ROOT_API_KEY" \
  "$EDGER/api/admin/workers/contador/data/backup"
# {"backup":{"name":"20261227T133038100Z","bytes":169533440,"durationMs":97}}
```

A cópia fica em `<primeira raiz de workers>/.edger/workerd-backups/<app>/<nome>/`, com a
mesma árvore da pasta dos dados. No nome da pasta, um caractere que não é letra
minúscula, dígito ou `-` vira `_xx`: `@time/app` fica em `_40time._40time_2fapp`. São mantidas as 3 últimas de cada app. **Elas estão no
mesmo volume dos dados:** leve-as para outro lugar, como em "Copiar de tempos em tempos".

- O app para só enquanto o EdgeR anota o que existe, e as visitas esperam. O tempo depende
  do número de arquivos do R2 e do KV, não do tamanho deles: num build de debug,
  27 ms com 10 mil objetos do R2, 0,15 s com 50 mil e 0,5 s com 150 mil. O limite é de
  3 s; acima dele o EdgeR tenta de novo, até cinco vezes, e responde 503
  `WORKERD_DATA_BUSY`. D1, KV, R2 e
  filas são copiados como estavam nesse instante. Cada Durable Object é copiado depois,
  inteiro e com o seu alarme, num instante só dele. Um alarme pode tocar de novo depois de
  restaurado.
- Antes de valer, a cópia é conferida com o próprio índice: cada arquivo do R2 tem de ter o
  tamanho e o MD5 que o índice diz; cada valor grande do KV, o tamanho que tinha no
  instante da cópia (o índice do KV não guarda tamanho nem hash). Se algo não bater, ela é
  refeita uma vez. Se ainda não bater, nada é guardado, as cópias anteriores ficam, a
  resposta é 503 `WORKERD_DATA_UNAVAILABLE`, e o log diz o arquivo e o motivo. Isso também
  acontece quando o arquivo já está danificado nos dados do app: regrave ou apague esse
  objeto.
- Durante uma cópia grande, o disco é dividido com o app, e as escritas ficam mais lentas.
- Sem espaço para mais uma cópia inteira, a resposta é 507 `WORKERD_BACKUP_NO_SPACE`, e
  nada começa. O volume precisa aceitar hard links.
- Durante uma migração, ou se o app não parar a tempo, a resposta é 503
  `WORKERD_DATA_BUSY`.

**Copiar de tempos em tempos** (EDG-211). `EDGER_WORKERD_BACKUP_EVERY=6h`, ou
`workerdBackup.every` no chart, faz o EdgeR copiar sozinho os dados de cada app. O valor é
um tempo de `1m` ou mais; vazio, o padrão, ou `0` desliga; um inválido gera um `warn` e
também desliga.

- **Quando.** Um app é copiado quando a cópia mais nova dele tem essa idade, ou quando não
  tem nenhuma. A idade vem do nome da cópia no disco, então reiniciar o EdgeR não adianta
  nem repete uma cópia. Só a instância que lidera copia, um app por vez. O app que foi
  excluído também é copiado enquanto os dados dele existirem.
- **Onde.** Ao lado das outras, com o nome `scheduled-<data>`. As 3 últimas de cada app
  ficam, ou o número de `EDGER_WORKERD_BACKUP_KEEP` (`workerdBackup.keep` no chart, de 1 a
  1000; EDG-236), à parte das 3 que alguém pediu: uma nunca apaga a outra. Com
  `every: 1h` e `keep: 24`, por exemplo, há um dia de cópias de hora em hora. Uma pasta com outro nome,
  posta ali por uma pessoa, nunca é apagada. Com o padrão, conte com até 7 vezes o tamanho
  dos dados no volume, e mais as pastas `before-`.
- **Uma falha** gera um `warn` e o evento `workerd.data_backup` com `outcome: failed`, e o
  EdgeR tenta de novo em 5 min, ou no intervalo, se ele for menor. Os outros apps são copiados normalmente.
- **O alerta.** `edger_workerd_backup_timestamp_seconds{worker,namespace}` é a hora da cópia
  mais nova de cada app, de qualquer tipo, e `0` quando não há nenhuma. É lida do disco uma
  vez por minuto. Avise quando a idade passar de umas duas vezes o intervalo:
  `time() - edger_workerd_backup_timestamp_seconds > 43200`.
- **Leve para fora do servidor.** Copie a pasta mais nova de cada app, por exemplo com `tar`,
  num prazo menor que três intervalos, porque a mais velha é apagada. Uma pasta com nome
  iniciado por ponto está incompleta: ignore-a. Para trazer de volta, veja "O app não precisa
  estar instalado", abaixo.

**Ver o que um app guarda** (EDG-221). Só o root. Os nomes são os que o código do app usa
(`kind` é `d1`, `r2`, `kv`, `durable_object` ou `queue`) e vêm da versão que está no ar;
`bytes` é o que a pasta do app ocupa no disco, de todas as versões; `lastCopyAt` é a hora da
cópia mais nova, em milissegundos, ou `null`. Pelo Pod: `edger admin data show contador`.

```sh
curl -H "Authorization: Bearer $ROOT_API_KEY" "$EDGER/api/admin/workers/contador/data"
# {"version":"1.0.0","stores":[{"kind":"d1","name":"DB"}],"bytes":169533440,
#  "lastCopyAt":1798378238100}
```

**Ver o que pode ser restaurado:**

```sh
curl -H "Authorization: Bearer $ROOT_API_KEY" \
  "$EDGER/api/admin/workers/contador/data/backups"
# {"backups":[{"name":"20261227T133038100Z","bytes":169533440,"replaced":false}]}
```

**Restaurar** uma delas, com o EdgeR no ar:

```sh
curl -X POST -H "Authorization: Bearer $ROOT_API_KEY" -H "Content-Type: application/json" \
  -d '{"backup":"20261227T133038100Z"}' \
  "$EDGER/api/admin/workers/contador/data/restore"
# {"restored":"20261227T133038100Z","bytes":169533440,"durationMs":412,"stoppedMs":38,
#  "replaced":"before-20270102T091500120Z"}
```

Pelo Pod: `edger admin data backups contador` e
`edger admin data restore contador 20261227T133038100Z --yes`.

- **O que acontece.** O EdgeR copia e confere tudo com o app no ar. Só então o processo do
  app termina as visitas que tem, em até 10 s, e as duas pastas trocam de lugar numa
  operação só. As visitas que chegam nesse intervalo esperam. Os outros apps não param.
- **Dá para desfazer.** Os dados que o app tinha ficam em `before-<data>`, ao lado das
  cópias, e são restaurados do mesmo jeito. Eles não contam entre as 3 cópias, e **nada os
  apaga sozinho**: remova a pasta quando não precisar mais. O `replaced` da resposta é o nome
  dela, ou `null` se o app não tinha dados.
- **Uma cópia danificada é recusada** com 409 `WORKERD_BACKUP_DAMAGED`, antes de o app parar,
  e o log diz o arquivo. A conferência é a mesma da cópia, mais a das páginas de cada banco.
- **Uma queda no meio** deixa os dados de antes ou os da cópia, nunca uma mistura. Os que
  saíram ganham o nome `before-` no início seguinte ou na cópia seguinte.
- **O app não precisa estar instalado.** Para recuperar outro servidor, ponha a pasta da cópia
  em `<primeira raiz de workers>/.edger/workerd-backups/<app>/`, restaure e depois instale o
  app. A pasta e os arquivos têm de ser do usuário do EdgeR.
- **As migrações que faltarem na cópia** são aplicadas no início seguinte.
- Outra cópia, restauração ou exclusão em andamento responde 409
  `WORKERD_DATA_OPERATION_IN_PROGRESS`. Sem espaço para mais uma cópia inteira, 507
  `WORKERD_BACKUP_NO_SPACE`. Se o app não soltar os dados a tempo, 503 `WORKERD_DATA_BUSY`, e
  nada muda. O sistema de arquivos precisa aceitar a troca de duas pastas (ext4, XFS e Btrfs
  aceitam).

**Apagar** os dados de um app que não está mais instalado:

```sh
curl -X DELETE -H "Authorization: Bearer $ROOT_API_KEY" \
  "$EDGER/api/admin/workers/contador/data?confirm=contador"
# {"name":"contador","freedBytes":1056948224,"backups":3}
```

Com alguma versão instalada, ligada ou não, a resposta é 409 `WORKERD_DATA_IN_USE`: apague
o app antes. Uma versão que está no disco e não carregou também conta, seja qual for o
nome da pasta: vale o `name` do manifesto. Se o EdgeR não consegue ler uma pasta das raízes
de workers, a resposta também é 409, porque ela pode ser do app, e o log diz qual é:
conserte-a ou remova-a. A pasta `lost+found` do sistema de arquivos não conta. `confirm` tem de ser o nome do app. As cópias continuam, e `backups` diz
quantas são; para apagá-las, remova a pasta delas.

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

- **Dados no export de estado.** `edger-state.json` diz `"workerdData": "excluded"`, e sai
  um `warn` no log. Use a rota de cópia. Não há cópia agendada.
- **Limite de disco.** Um app pode encher o volume. Acompanhe
  `edger_workerd_data_bytes{worker,namespace}` em `/metrics`, medido no máximo uma vez
  por minuto.
- **Exclusão junto com o app.** Apagar o app não apaga os dados: a resposta do delete da
  última versão traz `"data": "kept"`. Os dados ficam com o nome do app: quem instalar esse
  nome depois os encontra, inclusive com outra chave de API, como já ocorre com os
  segredos. Para apagar tudo de uma vez, root usa `DELETE /api/admin/workers/{app}?purge=true`
  (`edger admin workers delete <app> --all-versions --purge --yes`, ou **Excluir aplicação** no
  console): saem as versões, os dados e os segredos, e as cópias ficam no servidor. Se os dados
  ou os segredos não puderem sair depois das versões, a resposta diz em `failures` o que ficou e
  por quê; o mesmo pedido de novo tenta o resto. A rota de exclusão dos dados continua.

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
- Quando o processo cai antes de aceitar a conexão de uma visita, nada foi enviado, e
  a visita vai para o processo seguinte, também num `POST`. Uma visita que o app já
  pode ter recebido não é repetida pelo motor.
- `memoryMb` vale para o processo inteiro, com todas as visitas da versão. O
  workerd parado já ocupa dezenas de MB.
- O processo termina com o EdgeR, também quando o EdgeR é morto (só no Linux). O mesmo
  vale para os processos do Deno.

## WebSocket

Um app aceita um WebSocket como na Cloudflare, com `WebSocketPair` e uma resposta 101,
no próprio módulo ou num Durable Object (EDG-216). `acceptWebSocket`, com o objeto que
dorme entre as mensagens, também funciona.

- **Sem prazo e sem vaga.** Depois do 101 a conexão não conta em `maxProcesses`, e
  `timeout` e `streamTimeout` não valem para ela. O EdgeR passa os bytes sem ler e não
  envia nada por conta própria. O processo fica enquanto houver uma conexão, também
  depois do `ttl`.
- **Limite de conexões.** 1024 na instalação e 256 por app, todas as versões juntas
  (chart `websocket.maxConnections` e `websocket.maxConnectionsPerApp`). Acima disso o
  pedido recebe 503 `WEBSOCKET_CAPACITY`, com `Retry-After: 5`, sem chegar ao app.
- **Quando o EdgeR encerra.** Num recycle, num disable, numa troca de arquivos ou quando
  outra versão passa a usar os dados do app; no desligamento do EdgeR; e quando o
  processo cai. O navegador vê o código 1006: o cliente precisa conectar de novo, como
  em qualquer queda de rede. Sem dados, um promote não encerra as conexões da versão
  antiga enquanto ela estiver ligada.
- **Quem confere a origem é o app.** Um navegador deixa qualquer página abrir um WebSocket
  para qualquer endereço e manda os cookies. Compare `Origin` antes de aceitar.
- **Um proxy na frente pode ter prazo próprio.** A Cloudflare, por exemplo, encerra uma
  conexão parada. Uma mensagem de tempos em tempos evita isso.
- Um cliente que some sem avisar é percebido pelo sistema em poucos minutos (keepalive do
  TCP), quando a conexão dele é direta com o EdgeR.
- `ttl: 0` e a chamada pelo console (`invoke`) não aceitam WebSocket: o app recebe o
  pedido sem `Upgrade`.
- `/metrics` tem `edger_websocket_connections`, `edger_websocket_accepted_total` e
  `edger_websocket_refused_total`, por app. O pedido aparece no log com status 101.

## Rede

Um app alcança os endereços do `allowNet` do manifesto; sem ele, os de
`EDGER_WORKERD_ALLOW_NET`; sem nenhum dos dois, nenhum endereço (EDG-231). É a mesma
regra do motor Deno.

```yaml
allowNet: ["api.stripe.com:443", "*.example.com"]
```

- Cada item é um nome, `*.nome` (só o que está abaixo dele) ou um IP, com ou sem porta.
  Sem porta valem todas. Um item que não se entende recusa o pacote.
- `EDGER_WORKERD_ALLOW_NET` (chart `runtime.workerdAllowNet`) vale para os apps que não
  declaram a lista: `true` abre, uma lista separada por vírgulas limita.
- Nenhuma lista libera um endereço privado, de loopback ou os de
  `EDGER_EGRESS_BLOCK_CIDRS` e `EDGER_NODE_IP`, nem por um nome que aponte para eles.
- Um redirecionamento é outra chamada e também precisa estar na lista.
- Uma chamada recusada falha no app como erro de rede. O motivo sai no console do app,
  `EdgeR: a call to <destino> did not go out`: uma linha por destino e motivo, e no
  máximo 32 por processo.

Duas travas fazem isso. Cada processo tem um porteiro do EdgeR em `127.0.0.1`, por onde
saem `fetch` e WebSocket, e o kernel (Landlock) só deixa o processo abrir TCP para a porta
dele. Por isso:

- **Linux 6.7 ou mais novo é obrigatório** para um app com a rede limitada. Num kernel
  mais antigo ele não inicia, com `WORKERD_SPAWN_FAILED`, em vez de ficar aberto sem
  aviso. Fora do Linux, só para desenvolvimento, o porteiro limita `fetch` e um `warn`
  diz que `connect()` fica de fora.
- `connect()` e `node:net` não funcionam num app limitado, nem para um endereço da lista.
  Um WebSocket sem TLS (`ws://`) também não.
- O Landlock limita a porta, e não o endereço, e não cobre o DNS: o nome usado num
  `connect()` ainda é consultado. Mantenha a NetworkPolicy do cluster, que precisa
  permitir o que os apps usam.

## Limites

- Experimental.
- `request.url` tem o esquema do visitante quando ele chega pelo domínio do app: o
  primeiro valor de `X-Forwarded-Proto` (EDG-230). Nos outros endereços ele é
  `http://edger.local`, como no Deno. Fora do Linux, começa sempre com `http://`.
- Um app com `allowNet`, ou fechado por padrão, só sai por `fetch`, WebSocket com TLS,
  `node:http` e `node:https` (ver "Rede").
- `fetch` com `redirect: "error"` falha sempre, com um `TypeError`: é regra do workerd. Use
  `redirect: "manual"` e trate a resposta 3xx como erro; a chave do pedido também não segue
  para o outro endereço. O Deno aceita os dois, então este erro só aparece na troca de motor.
- O caminho chega ao app sem a barra final: `/app/a/` vira `/a` (EDG-217). Num site com
  subpastas, use `html_handling: "none"` nos `assets`.
- Um app não chama outro por binding (`services`), e dois apps não dividem um banco.
- Não há `workflows` nem banco gerenciado. Os limites dos dados estão em "O que não há".
- O trabalho de `waitUntil` que ainda não terminou se perde quando o processo sai.
- A Cache API não tem limite próprio. Ela grava na pasta do processo e se perde com
  ele; num app com dados, grava na pasta dos dados e fica.

## Testes

`EDGER_WORKERD_BIN=<binário> cargo test -p edger-orchestrator --test workerd_e2e --test workerd_data_e2e --test workerd_ops_e2e --test workerd_restore_e2e --test workerd_network_e2e --test workerd_websocket_e2e -- --ignored`,
ou `scripts/real-tests.sh workerd`. As recusas não precisam do binário:
`edger-isolation/tests/workerd_config.rs` e `edger-orchestrator/tests/workerd_install.rs`.
