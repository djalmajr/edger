# `edger admin`: operar o EdgeR de dentro do pod (EDG-102)

`edger admin` é um cliente da API administrativa local. Não há ferramenta
nova na imagem: o mesmo binário, chamado com `admin` como primeiro
argumento, fala HTTP com a instância que roda no pod. Nunca lê nem escreve
os arquivos do EdgeR direto; valem as mesmas regras, travas e eventos da
API. Sem nenhum argumento, o binário é o servidor.

`edger --version` (ou `-V`) e `edger --help` (ou `-h`) só escrevem um texto.
Qualquer outro argumento é recusado com código 2, sem iniciar nada (EDG-206):
um segundo EdgeR no mesmo pod dividiria o volume e a memória com o primeiro.

```sh
kubectl -n edger exec deploy/edger -- edger admin workers list
kubectl -n edger exec deploy/edger -- edger admin state export > estado.zip
```

## Endereço e credencial

- Endereço: `PORT` e `EDGER_BIND`, pelas mesmas funções do servidor. Um
  endereço "todos" (`0.0.0.0`, `::`) vira o loopback da mesma família.
  Não há uso remoto nesta versão.
- Credencial: a mesma leitura do `ControlAuth` — `EDGER_ROOT_KEY_FILE`
  antes de `ROOT_API_KEY`. Nunca por argumento, e não existe opção para
  passar uma. Sem nenhuma, o pedido vai sem credencial; uma configurada que
  não pode ser lida é erro, com código 1 e sem pedido. A chave nunca
  aparece na saída, em erro nem em `Debug`, e o cliente não segue
  redirecionamento nem usa proxy (`no_proxy()`, limite de 5 s só para
  conectar): a chave não sai da máquina.
- O comando não inicia `tracing`, não abre banco, volume nem trava, e não
  vira guardião com `EDGER_SPARE=on`.

## Comandos

| Comando | Rota |
|---|---|
| `workers list` | `GET /api/admin/workers` |
| `workers enable <app> [--version <v>]` | `POST /api/admin/workers/{app}/enable` |
| `workers disable <app> [--version <v> \| --all-versions]` | `POST /api/admin/workers/{app}/disable` (`--all-versions`: `?all=true`, o app inteiro sai do ar de uma vez) |
| `workers promote <app> <version>` | `POST /api/admin/workers/{app}/promote?version=<v>` |
| `workers recycle <app> <version>` | `POST /api/admin/workers/{app}/recycle?version=<v>` |
| `workers health <app> <version>` | `POST /api/admin/workers/{app}/health-check?version=<v>` |
| `workers delete <app> (--version <v> \| --all-versions [--purge]) --yes` | `DELETE /api/admin/workers/{app}` (`--purge`: `?purge=true`, apaga também os dados do app no workerd e os segredos; as cópias dos dados ficam) |
| `workers inspect <file.zip\|-> [--staged]` | `POST /api/admin/workers/inspect` (confere e não instala; `address` diz onde a versão vai responder, ou `null`; no workerd, `databaseChanges` diz quais migrações ela ainda vai aplicar, por banco) |
| `workers install <file.zip\|-> [--force --expected-revision <rev>] [--staged]` | `POST /api/admin/workers/install` |
| `workers cleanup [--keep <n>] [--yes]` | `POST /api/admin/workers/cleanup` (sem `--yes` só lista as versões antigas que sairiam; com `--yes` apaga, `apply=true`) |
| `workers rescan [--dry-run]` | `POST /api/admin/workers/rescan` (sem `--dry-run`: `dryRun: false`) |
| `deployments list <app> [--limit <n>] [--before <id>]` | `GET /api/admin/workers/{app}/deployments` (histórico de quem publicou, por onde, quando — EDG-221) |
| `deployments live` | `GET /api/admin/deployments` (a troca que pôs no ar a versão que atende agora, em cada app — EDG-221) |
| `env list <app> <version>` | `GET /api/admin/workers/{app}/env?version=<v>` |
| `env set <app> <version> <name> [--recycle]` | `PUT /api/admin/workers/{app}/env/{name}?version=<v>` (valor só na entrada padrão) |
| `env delete <app> <version> <name> [--recycle] --yes` | `DELETE /api/admin/workers/{app}/env/{name}?version=<v>` |
| `env restore <app> <version> <name> [--recycle]` | `POST /api/admin/workers/{app}/env/{name}/restore?version=<v>` (volta ao valor do pacote) |
| `secrets list <app>` | `GET /api/admin/workers/{app}/secrets` |
| `secrets set <app> <name> [--recycle]` | `PUT /api/admin/workers/{app}/secrets/{name}` (valor só na entrada padrão) |
| `secrets restore <app> <name> <version> [--recycle]` | `POST /api/admin/workers/{app}/secrets/{name}/restore?version=<n>` (o valor antigo volta como versão nova) |
| `secrets bind <app> <name> <key> <field> [--version <n>] [--recycle]` | `PUT /api/admin/workers/{app}/secrets/{name}/reference` ([cofre externo](external-secrets.md)) |
| `secrets rotate <app> <name> [--recycle]` | `POST /api/admin/workers/{app}/secrets/{name}/rotate` |
| `secrets delete <app> <name> --yes` | `DELETE /api/admin/workers/{app}/secrets/{name}` |
| `keys list` | `GET /api/admin/keys` |
| `keys create <name> --permissions <a,b> [...]` | `POST /api/admin/keys` |
| `keys rotate <id> [--grace-seconds <s>] --yes` | `POST /api/admin/keys/{id}/rotate` |
| `keys revoke <id> --yes` | `POST /api/admin/keys/{id}/revoke` |
| `keys delete <id> --yes` | `DELETE /api/admin/keys/{id}` |
| `database show <app>` | `GET /api/admin/workers/{app}/database` |
| `database create <app> --quota-bytes <bytes>` | `PUT /api/admin/workers/{app}/database` |
| `database backup <app>` | `POST /api/admin/workers/{app}/database/backup` |
| `data backup <app>` | `POST /api/admin/workers/{app}/data/backup` |
| `data show <app>` | `GET /api/admin/workers/{app}/data` (onde a versão no ar guarda os dados, o tamanho e a última cópia) |
| `data backups <app>` | `GET /api/admin/workers/{app}/data/backups` |
| `data restore <app> <copy> --yes` | `POST /api/admin/workers/{app}/data/restore` |
| `data delete <app> --yes` | `DELETE /api/admin/workers/{app}/data?confirm=<app>` |
| `cron list` | `GET /api/admin/cron/jobs` |
| `events [--worker ...] [--limit ...]` | `GET /api/admin/observability/events` |
| `stats` | `GET /metrics/stats` |
| `state export [--output <file>]` | `GET /api/admin/state/export` |
| `call <METHOD> </api/admin/...> [--body -]` | qualquer outra rota da Admin API |

`edger admin --help` e `edger admin <grupo> --help` listam os comandos da
tabela. Cada nome de app, versão, segredo e id entra no caminho ou na
consulta com escape de porcentagem: um nome como `@escopo/app` ou `../x`
nunca muda a rota.

## Regras de uso

- `secrets set`: o valor vem só da entrada padrão; um único `\n` final sai;
  vazio é erro de uso, antes de qualquer pedido. Um valor passado como
  argumento é erro de uso, e a mensagem não o repete. `env set` lê do mesmo jeito,
  mas aceita um valor vazio.
- `workers inspect` e `workers install <arquivo.zip|->`: `-` lê o zip da entrada padrão.
- `state export` escreve na saída padrão ou em `--output <arquivo>` (que
  não pode existir); com a saída padrão num terminal, recusa e diz como
  redirecionar. Um download cortado termina com erro e, com `--output`,
  sem o arquivo.
- O que apaga (`workers delete`, `env delete`, `secrets delete`, `keys delete`,
  `keys revoke`, `data delete`) e o que troca um segredo (`keys rotate`)
  exigem `--yes`; sem ela, erro de uso que diz o que seria atingido, sem pedido nenhum. `workers delete` pede ainda a
  versão ou `--all-versions`.
- `workers install --force` pede a revisão que vai ser trocada
  (`--expected-revision`), como a API.
- Depois de `--`, nada mais é opção: serve para um nome que começa com `--`.
  Um valor de opção que começa com `--` vai com `=` (`--version=--x`).
- Opção vazia é erro de uso. Uma chave que não pode dar host novo a nenhum
  app se cria com `--hosts ,`; sem `--hosts`, vale o escopo de `workers`.
- Em `call`, a barra do nome com namespace vai como `%2F`:
  `/api/admin/workers/%40escopo%2Fapp/files`.

## Limites

- `call` mostra a resposta quando ela termina: não serve para o fluxo
  contínuo de eventos (`observability/events/stream`).
- Um `state export --output` interrompido (Ctrl-C) deixa o arquivo pela
  metade: apague-o antes de repetir.
- Com o `EDGER_APPS_URL` no próprio endereço local (`127.0.0.1`, só em
  desenvolvimento), esse endereço responde os apps e o comando recebe 404.

## Saída e códigos de saída

Listas saem como tabela simples; o resto, como `campo: valor`. `--json`
imprime o corpo da API como veio. Texto que vem da API e vai para um
terminal perde os caracteres de controle (não em `--json`). Uma resposta de
`call` que não é texto, como um arquivo baixado, sai como veio.

| Código | Significado |
|---|---|
| `0` | sucesso |
| `1` | recusa da API ou falha de conexão |
| `2` | erro de uso |

Erro de API sai como `CÓDIGO: mensagem` na saída de erro. Saída padrão
fechada no meio (`| head`) não gera pânico.

## Quem tem `exec` no pod opera como root

A chave está montada no pod, então quem tem `exec` nele já pode chamar a
Admin API com ela — isso já era verdade hoje, antes do comando. `edger
admin` não muda esse fato: só dispensa a ferramenta externa.
