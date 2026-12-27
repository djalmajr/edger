# Motor workerd (experimental, EDG-152)

Com `EDGER_JS_RUNTIME=workerd`, uma instalação do EdgeR atende apps feitos para a
Cloudflare Workers: um módulo com `export default { fetch }` e um `wrangler.json`.
Deploy, versões, endereços e segredos são os de sempre. O motor vale para a
instalação inteira, e não para um app; SPA estática e WASM não mudam.

## Variáveis

| Variável | O que faz |
|---|---|
| `EDGER_JS_RUNTIME` | `deno` (padrão), `bridge` ou `workerd`. Outro valor gera um `warn` e usa o padrão. |
| `EDGER_WORKERD_BIN` | Caminho do binário. Padrão: `workerd` no `PATH`. |

No boot, o EdgeR executa o binário com `--version`, por no máximo 10 s, antes de
escrever qualquer coisa. Se isso falhar, o boot termina com erro. As variáveis
`EDGER_STREAM_DETACH_MAX_BYTES`, `EDGER_STREAM_DETACH_TOTAL_BYTES` e
`EDGER_STREAM_MAX_DURATION_MS` valem como no Deno.

O binário testado no CI é o do pacote npm `@cloudflare/workerd-linux-64`
1.20261223.1 (`workerd 2026-12-23`). A imagem e o chart ainda não o incluem.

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
| `d1_databases`, `kv_namespaces`, `r2_buckets`, `durable_objects`, `migrations`, `queues`, `workflows`, `triggers` | Recusados: ainda não aceitos. |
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
- Não há dados: D1, KV, R2, Durable Objects, filas e banco gerenciado.
- O trabalho de `waitUntil` que ainda não terminou se perde quando o processo sai.
- A Cache API grava na pasta do processo, sem limite próprio, e se perde com ele.

## Testes

`EDGER_WORKERD_BIN=<binário> cargo test -p edger-orchestrator --test workerd_e2e -- --ignored`,
ou `scripts/real-tests.sh workerd`. As recusas não precisam do binário:
`edger-isolation/tests/workerd_config.rs` e `edger-orchestrator/tests/workerd_install.rs`.
