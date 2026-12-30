# Segredos em um cofre externo (EDG-69)

O valor de um segredo de app pode ficar em um OpenBao ou em um HashiCorp Vault, no
motor KV v2. O EdgeR só lê. No cofre dele fica uma **referência**: a chave, o campo e a
versão. O manifesto do app não muda: ele continua declarando só o nome em `secrets:`.

## Como funciona

- **O caminho é sempre `<mount>/<prefix>/<app>/<key>`.** Quem vincula informa só `key`,
  em segmentos de letras, números, `-`, `_` e `.`. Nenhuma grafia sai da pasta do app,
  embora a credencial do EdgeR leia as pastas de todos. O app `@time/loja` tem a pasta
  `<prefix>/@time/loja`.
- **A referência tem versão fixa.** Vincular sem dizer a versão usa a mais nova daquele
  momento. Um valor novo no cofre externo só chega ao app quando alguém pede a troca
  (`rotate`). Cada troca é uma versão nova do segredo no EdgeR, então `secretVersions`,
  `restore` e a recusa de apagar o que está em uso valem como para um valor guardado aqui.
- **Os processos em execução guardam o valor com que começaram.** Use `recycle=true`
  (que também pede `workers:toggle`) para trocar na hora. Um app WASM lê a cada visita.
- **O valor lido fica em memória por 60 s**, porque um app WASM resolve a cada visita.
  Sem resposta do cofre externo, o valor já lido vale por até 1 h. Uma versão destruída
  no cofre externo leva esse tempo para deixar de valer aqui.

## Quando o cofre externo falha

| Situação | Código | O que acontece com o app |
|---|---|---|
| Não responde, está selado ou recusa o login | `SECRET_PROVIDER_UNAVAILABLE` (503 nas rotas) | Um processo novo não inicia, e tenta outra vez na visita seguinte. O que já roda continua |
| A chave, o campo ou a versão não existe, ou a política não deixa ler | `SECRET_REFERENCE_MISSING` (404 nas rotas) | Um processo novo não inicia |

O app nunca inicia sem a variável. Cada leitura tem um prazo só, com o login e até três
chamadas dentro dele (`EDGER_SECRETS_KV_TIMEOUT_MS`). Depois de uma falha, ninguém
pergunta de novo por 5 s. Erros e log não têm endereço, caminho, credencial nem valor.

## Configuração

Precisa do cofre do EdgeR (`EDGER_SECRETS_KEY_FILE`). Uma configuração incompleta ou
inválida impede a partida; o cofre externo não é consultado na partida.

| Variável | Chart (`externalSecrets.`) | Valor |
|---|---|---|
| `EDGER_SECRETS_KV_URL` | `url` | `https://host[:porta]`; vazio desliga |
| `EDGER_SECRETS_KV_MOUNT` | `mount` | motor KV v2 (padrão `secret`) |
| `EDGER_SECRETS_KV_PREFIX` | `prefix` | pasta das pastas dos apps (padrão `edger`) |
| `EDGER_SECRETS_KV_NAMESPACE` | `namespace` | `X-Vault-Namespace` |
| `EDGER_SECRETS_KV_ROLE` | `kubernetes.role` | login com o token da conta de serviço |
| `EDGER_SECRETS_KV_AUTH_PATH` | `kubernetes.authPath` | caminho do método de login (padrão `kubernetes`) |
| `EDGER_SECRETS_KV_JWT_FILE` | montado pelo chart | arquivo do token da conta de serviço |
| `EDGER_SECRETS_KV_TOKEN_FILE` | `tokenSecret` | arquivo com um token do cofre, em vez do login |
| `EDGER_SECRETS_KV_CA_FILE` | `caConfigMap` | PEM da CA do cofre |
| `EDGER_SECRETS_KV_TIMEOUT_MS` | `timeoutMs` | prazo de cada leitura (padrão 5000, até 30000) |
| `EDGER_SECRETS_KV_ALLOW_HTTP` | não existe | `on` aceita `http://` fora desta máquina: a credencial e os valores passam abertos |

Use exatamente um dos dois logins. Os arquivos são lidos de novo a cada login, então
podem ser trocados sem reiniciar o EdgeR.

No cofre externo, a política só precisa de leitura:

```hcl
path "secret/data/edger/*" { capabilities = ["read"] }
```

## Gestão

| Ação | Rota | MCP | Permissão |
|---|---|---|---|
| Listar | `GET /api/admin/workers/{app}/secrets` | `edger.list_secrets` | `secrets:read` |
| Vincular | `PUT …/secrets/{nome}/reference` com `{"key","field","version"?}` | `edger.bind_secret` | `secrets:bind` |
| Trocar pela mais nova | `POST …/secrets/{nome}/rotate` | `edger.rotate_secret` | `secrets:rotate` |

Uma permissão não dá outra, e o escopo de apps da chave vale nas três. As ferramentas
MCP chamam as mesmas rotas. Nenhuma recebe ou devolve valor. No terminal do Pod:
`edger admin secrets bind <app> <nome> <key> <campo>` e
`edger admin secrets rotate <app> <nome>`. Eventos: `secret.bound` e `secret.rotated`.

## Limites

- O EdgeR não escreve no cofre externo, e não usa segredos dinâmicos nem o KV v1.
- Quem pode instalar uma versão do app pode ler os segredos dele, como no cofre do EdgeR.
- Um EdgeR anterior à 0.6.0 não lê referências: o app inicia sem a variável, com um
  `warn`. Antes de voltar, grave o valor no EdgeR (`secrets set`).
- O login é o do método `kubernetes`/`jwt`. O GCP Secret Manager está fora deste cartão.
