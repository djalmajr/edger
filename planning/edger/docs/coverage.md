# Cobertura medida (EDG-167)

Diz o que nenhum teste usa: funções e linhas do servidor em Rust, operações da API
de administração e jornadas do console. Não trava nada: nenhum PR depende do
número. O último resumo está em `coverage-records/summary.md`.

## Rodar

Precisa de Linux, Node 22 ou mais novo, `cargo-llvm-cov` 0.9.4 e do componente
`llvm-tools` do Rust. Os grupos com programas externos são opcionais: sem o
programa, a fonte aparece como `SKIP`.

```sh
cargo install cargo-llvm-cov --version 0.9.4 --locked
rustup component add llvm-tools

# Só para os grupos com programas externos. As variáveis são as de scripts/real-tests.sh.
scripts/build-wasm-fixtures.sh "$PWD/target/wasm-fixtures" > target/wasm-fixtures.env
set -a; . target/wasm-fixtures.env; set +a
export EDGER_DENO_BIN=... EDGER_SQLD_BIN=... EDGER_WORKERD_BIN=...
node tools/coverage/external-tools.mjs     # guarda os caminhos em target/coverage-tools/

# Só para a fonte `console`
(cd workers && bun install --frozen-lockfile)
(cd tests/browser && bun install --frozen-lockfile && npx e2e-web install chromium)

node tools/coverage/coverage.mjs run                  # tudo
node tools/coverage/coverage.mjs run --only sqld      # uma fonte
node tools/coverage/coverage.mjs report --missing     # os números e o que nunca foi usado
node tools/coverage/summary.mjs > coverage-records/summary.md
```

Numa máquina de 16 núcleos, com `CARGO_BUILD_JOBS=3`, tudo leva cerca de 25 min:
4,5 min de compilação (6 GB em `target/`), 6 min de `rust`, 3 de `runtime`, 6 de
`workerd` e 1 a 2 de cada uma das outras. A compilação é uma só para todas as fontes.

As rodadas ficam em `.coverage-runs/`, fora do Git, e se somam. Quando um arquivo
muda, o que foi medido nele deixa de contar. Para começar de novo, apague a pasta.

No CI, o job `Coverage` roda uma vez por semana e à mão, e publica o relatório como
artefato. Lá todos os programas são instalados, então uma fonte com `SKIP` deixa o
job vermelho (`all-measured.mjs`). No PR só rodam os testes dos coletores e a validação da configuração.

## Fontes

| Fonte | O que roda |
|---|---|
| `rust` | `cargo test --workspace` |
| `runtime`, `sqld`, `wasm`, `workerd` | os grupos de `scripts/real-tests.sh` |
| `console` | as jornadas do console num navegador real, contra um EdgeR medido |

Todas usam a mesma compilação. A coluna `only` diz o que se perderia sem a fonte.

## Como a contagem funciona

- `tools/coverage/` tem os scripts da skill `qa-workflow`, sem edição
  (`SKILL_VERSION` é o commit), e os coletores do EdgeR: `server.mjs`,
  `rust-lcov.mjs`, `operations.mjs`, `external-tools.mjs`, `all-measured.mjs`, `start.mjs` e `summary.mjs`.
- O `edger` que um teste inicia também conta, mesmo morto com `kill -9`: os
  contadores ficam no arquivo, e não na memória do processo. Cada processo tem o seu arquivo.
- Um teste que inicia um programa com ambiente limpo usa `clean_env()`, de
  `crates/edger-orchestrator/tests/support/clean_env.rs`, no lugar de `env_clear()`.
  Ele repassa só `LLVM_PROFILE_FILE` e `COVERAGE_DIR`. O EdgeR não os entrega aos apps.
- O código que nenhum usuário recebe não entra em total nenhum: o que está sob
  `cfg(test)`, `cfg(feature = "test-hooks")` ou `cfg(coverage)`, sozinho ou dentro de
  `all(...)`. Outra feature só de testes entra em `notProduct`, de `rust-lcov.mjs`.
- As operações vêm do código do roteador (`admin_api.rs`). Uma rota declarada de um
  jeito que `operations.mjs` não conhece é um erro. Rota nova também, até entrar em
  uma linha de `AREAS`: siga o handler dela e liste os módulos que ele chama. Na dúvida, liste.
- O servidor só registra as operações na compilação medida (`cfg(coverage)`, que
  o `cargo llvm-cov` liga). O binário de release não tem esse código.
- `ok` é 2xx e 3xx, `refused` é 4xx e `failed` é 5xx. Um método que a rota não tem não é uso.

## O que o número não prova

- Linha executada não é resultado conferido. Isso quem diz é a mutação.
- `ok` diz que a operação respondeu, e não que a resposta estava certa.
- Vários testes chamam o roteador dentro do próprio processo, sem rede. Eles contam como uso.
- O MCP passa pelas mesmas rotas, e a chamada dele conta como uso da operação.
- Uma operação só expira quando muda um dos arquivos dela em `AREAS`, que é escrita à
  mão. Um teste confere os módulos principais de cada grupo, e não os que um handler
  passar a chamar depois.
- Um teste que percorre todas as rotas de escrita numa instância em espera recebe 503
  de cada uma, e isso conta como `failed`. Um uso só com `refused` ou `failed` não prova
  que a operação funciona: olhe a coluna `outcomes`.
- O aviso de uma página sem contadores, na fonte `console`, é o app que
  `publish-an-app` abre em outra aba. Ele não é do console.
- Os testes unitários do console rodam numa página simulada e não entram aqui.
- O que ficou de fora, com o motivo, está em `notMeasured` de `coverage.config.json`.
