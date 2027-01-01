# Observabilidade do EdgeR

**Status:** observabilidade local do cPanel, séries curtas, health passivo, probe opcional, console seguro, release/drain, explorador global/scoped, live tail e exportação OTLP opt-in implementados.

## Objetivo

Definir uma fronteira local-first para métricas, eventos, erros, console logs e exportação OTEL. Logs no cPanel e as Admin APIs são capacidade essencial e funcionam sem backend externo; OTLP é um sink opcional e nunca a fonte de leitura do cPanel.

## Hierarquia do produto

1. **Essencial:** captura bounded, retenção curta, consulta/paginação, filtros, correlação, live tail e detalhes no próprio cPanel.
2. **Complementar:** `/metrics` para integração Prometheus e OTLP para Collector/backends externos.
3. **Regra de disponibilidade:** remover ou indisponibilizar toda integração externa não reduz a capacidade local de diagnosticar workers no cPanel.

## Sinais atuais verificados

| Sinal | Superfície atual | Limite atual |
|---|---|---|
| Métricas | `/metrics` e `/metrics/stats` | Snapshot/agregados em memória |
| Log do processo | saída padrão, por uma fila própria | 8.192 linhas e 8 MiB; o excesso é descartado e contado |
| Erros recentes | Admin API de errors/error-summary | Ring de 20 por nome de worker; apagar o app ou uma versão apaga os erros dele ou dela (EDG-141) |
| Dispatch | store operacional e `tracing` estruturado | Até 2.000 eventos globais / 200 por identidade |
| Console JS | stdout/stderr drenados para o store operacional | Bounded por linha, taxa, canal, identidade e capacidade global |
| Explorador local | `/cpanel/observability/logs` e workspace por versão | filtros/deep links, detalhe e páginas de 100 eventos |
| Live tail | SSE root-only | cursor, gap explícito, broadcast 256 e UI pausada por padrão |
| Séries curtas | `/api/admin/observability/series` | 30 s–15 min, buckets de 5–60 s, `durationP95Ms` da janela inteira (o dos buckets não se soma), reset/eviction explícitos |
| Health check | manifesto `healthCheck`, Admin API e cPanel | manual ou on-deploy; sem polling |
| OTEL | traces e logs OTLP gRPC ou HTTP/protobuf | feature/config opt-in; fila e timeout bounded |

## Contratos implementados

### Identidade

- Métricas: `namespace`, `worker`, `version` e enumerações limitadas como `state`/`cause`.
- Eventos e logs: identidade de métricas mais `processId`, `requestId` e `traceId` como campos, nunca como labels.
- A versão default e sua versão explícita compartilham o artefato, mas a UI preserva o pathname/roteamento observado.

### Envelope operacional

Campos allowlisted: ID monotônico, timestamp, source, kind, level, identidade, outcome, status, duration, request/trace ID e mensagem sanitizada opcional. Headers arbitrários, bodies, env, secrets, cookies e paths de filesystem são proibidos. Da pilha de um erro fica só o arquivo, com linha e coluna (`.../index.ts:2:9`); uma mensagem com um caminho do servidor cujo fim não é certo vira `[redacted]` inteira, como a que anuncia um segredo (EDG-193).

O evento `dispatch` e a linha `edger.dispatch` do log também levam o caminho da requisição, sem a query. Um app cujo caminho carrega segredo (link com token) declara `logPath: redacted` no manifesto (alias `log_path`; o padrão é `full`), e a versão que atendeu a requisição passa a gravar `[redacted]` no lugar do caminho (EDG-96). Método, status, código, mensagem, duração, content-type e console do app não mudam; se o próprio app escrever o caminho no console ou na mensagem de erro, ele continua visível. Há três limites: com `EDGER_LOG` em `debug` para `edger_orchestrator` ou `tower_http`, o caminho ainda aparece (escolha do operador); o log de acesso do proxy à frente do EdgeR é outro lugar, que este campo não alcança; e as linhas de cron mantêm o caminho do job, que vem do `cron[]` do manifesto e não de uma visita.

Um script de service worker recusado (`SERVICE_WORKER_SCOPE`, EDG-136) grava o evento `worker.service_worker_scope` (`warn`), com app, versão, código, método e o caminho pela mesma regra do `logPath`. É no máximo um por app e versão por minuto em cada instância; as recusas seguintes continuam respondendo 403, sem evento.

### Segredos conhecidos (EDG-64)

Um valor que o EdgeR entregou a um app é registrado, antes da entrega, num conjunto em memória do processo (`KnownSecrets`, `crates/edger-orchestrator/src/known_secrets.rs`): os valores do cofre, decifrados no único ponto que os decifra, a chave root e a forma em base64 da chave mestra do cofre. Valores com menos de 8 bytes não são procurados; valores de várias linhas também são procurados linha a linha, a partir de 16 bytes por linha, e na forma escapada para JSON quando ela difere. Até 4.096 valores e 4 MiB somando as formas procuradas ficam conhecidos até o fim do processo, para um processo antigo não vazar um valor já trocado; ao passar de qualquer limite sai o mais antigo que não foi entregue de novo. Um valor já conhecido só muda de lugar na ordem, sem remontar o conjunto, a não ser que o primeiro registro dele ainda não tenha terminado; um valor novo monta o conjunto em `register`, fora da trava da leitura, e `register` só volta com o conjunto novo valendo. Se montar falhar, a troca continua valor a valor, com um aviso único.

A troca por `[redacted]` acontece antes de guardar e antes de cortar no tamanho máximo: em `OperationalStore::record` (logo no console, no tail ao vivo e na API de eventos), nos últimos erros do worker, na mensagem de erro que vai para a resposta e na linha pronta em `log_writer.rs` (última barreira, com ou sem `otel`). Em `record`, os campos de identidade do próprio EdgeR — `kind`, `worker`, `version`, `namespace`, `process_id` e `outcome` — mantêm a regra anterior e não são trocados, porque o filtro por app e o escopo da chave leem esses campos; `message`, `path`, `method`, `content_type`, `request_id`, `trace_id` e `code` continuam trocados. A última barreira da linha do log troca esses campos também. A exportação OTLP troca o nome, os atributos e os eventos de span, e o corpo e os atributos do log, na mesma barreira. Uma linha marcada como cortada perde ainda o fim dela quando esse fim é o começo de um valor conhecido, com 8 bytes ou mais. O corpo que o app responde ao visitante não é tocado. Base64, codificação URL e um valor partido em duas linhas ficam de fora: a busca é por texto, linha a linha.

### Histórico de mudanças do app (EDG-221)

- Quem publicou, quem mudou o default e quem removeu, e por onde: uma linha por mudança que TERMINOU, gravada dentro do handler depois do commit — uma instalação recusada ou desfeita não deixa linha, e uma falha do store nunca desfaz a mudança (um `warn` e a mudança fica). Ligar ou desligar uma versão deixa a mesma linha `switched` do promote quando muda a versão que a rota sem versão responde: `previousDefault` é o antes, lido com os slots das versões em poder da operação, e `default` é a verdade de agora — quando nada responde, é nulo e a linha nomeia a versão que saiu; o toggle que não move nada não deixa linha. O que entra no índice sem um ato de publicar — boot, rescan, takeover — não deixa linha: o `defaultVersion` da listagem é a verdade de agora, o histórico é o ato. O arquivo é `<primeira raiz>/.edger/deployments.db`, sem variável do operador; nasce na primeira mudança, não no boot, e uma instância que só serve tráfego nunca o cria. Não entra na exportação de estado.
- O autor vem do principal E da credencial: `root` para a token root ou uma sessão da conta root, `user` para uma sessão de usuário ou uma identidade OIDC, `key` para uma key. O canal segue a ordem marca MCP → sessão → comum: `mcp` só pela extensão do self-dispatch (nenhum header a forja), `console` quando o token do `Authorization` começa por `ses-` — o principal sozinho não diz, porque o root da console carrega o principal do root —, e `api` para o resto.
- `GET /api/admin/workers/{name}/deployments` (`workers:read`, o app no escopo da credencial, `no-store`) pagina da mais nova para a mais antiga (`limit` 1..100, default 20; `next` só quando existe linha mais antiga), responde o app que saiu da instalação enquanto houver linha (404 sem linha nem app) e 503 `DEPLOYMENTS_UNAVAILABLE` quando o arquivo não pode ser lido — nunca a lista vazia, que é outra verdade. Quem lê: sessão, OIDC e root veem todos os nomes; uma API key só vê o nome da PRÓPRIA key, pelo NÚMERO gravado com a linha (o nome não é único e uma key renomeada não perde o histórico dela). `unrecorded` lista as versões da instalação sem nenhuma linha (de antes do histórico, ou postas no disco por outra instalação), da mais nova para a mais antiga, e `installed` diz por linha se a versão ainda está na instalação.
- `GET /api/admin/deployments` (`workers:read`, `no-store`) responde, em `live`, um item por app que a credencial vê: a linha mais nova que pôs no ar a versão que atende agora (`app` mais os campos da linha), com a mesma regra dos nomes. O app sem versão que atenda, ou cuja troca é de antes do histórico, não está na resposta. É o que a lista de apps usa, com um pedido só.
- A instalação aceita `note` (query, argumento MCP): no máximo 200 caracteres aparados, e uma linha só — sem controles nem marcas invisíveis de direção/formato (`breaks_one_line`; os joiners U+200C/U+200D passam), 400 antes de qualquer escrita, guardada depois de `redact_message`. A mesma regra vale para o que `edger admin` imprime, para a nota guardada e a linha impressa nunca discordarem. Uma linha `published` leva `previousDefault` `null` na primeira instalação (não substitui nada) e o default que está de pé numa instalação staged ou inativa (não tocou em nenhum).
- A cota é de 500 linhas POR APP, as mais antigas apagadas na mesma transação do insert. O arquivo segue o cofre e o registro (EDG-147): um `dev`/`ino` diferente no caminho é erro, nunca recomeço silencioso, e nada é criado sobre um caminho que já tem outro arquivo. A pasta `.edger` que já existe mantém o modo dela (com o grupo do volume); só a que este código cria nasce 0700.
- `edger admin deployments list <app> [--limit] [--before]` lê a mesma rota, e `edger admin deployments live` lê a de todos os apps.
- A console mostra esse histórico na tela Implantações do app (`/cpanel/workers/<app>/deployments`, aberta pelo nome do app na lista de Aplicações; só precisa de `workers:read`): o card "No ar agora" traz a versão que atende às visitas, com a nota e a linha de quando e por quem ela entrou no ar (lida da linha mais nova cujo `default` é ela; um nome escondido vira "uma pessoa" ou "outra chave", sempre em texto) e a saúde quando há `observability:read`; quando a linha da própria versão aponta uma `previousDefault` ainda instalada, o botão "Voltar para {version}" faz o promote com a mesma confirmação da linha da versão, e o card diz "Nenhuma versão atende às visitas" quando nada responde. O "Histórico" tem uma linha por versão instalada, e por versão removida que tenha linha `published`, da mais nova para a mais antiga — a linha da versão tem o botão "Voltar para esta", "Pacote removido" quando o pacote saiu, "Publicada antes de o histórico começar" para a versão instalada sem linha `published`, sempre por último: toda versão instalada tem uma linha, ou ninguém poderia voltar para ela. Quem não tem `workers:promote` vê os botões de voltar desabilitados, com o motivo. Quando o histórico não pode ser lido, o erro aparece acima da lista das versões, que continua com os seus botões, e nunca no lugar dela; "Mostrar mais antigas" acrescenta a página seguinte do `next`. A aba ao lado, Metrics, abre as estatísticas de acesso com o mesmo cabeçalho, e fica desabilitada com o motivo quando falta `observability:read`.

### Limites

- Store, captura de console, SSE e exporter usam filas bounded.
- Capacidade global, capacidade por identidade, TTL, truncamento e dropped/evicted counters são configuráveis e testados.
- O store atual mantém até 2.000 eventos globais e 200 por identidade no processo atual. Reiniciar o EdgeR limpa a retenção.
- Com `EDGER_CONSOLE_LOGS_PERSIST=on` (EDG-43, desligado por padrão), o console dos apps também fica no volume, com cota por app. Ver "Console guardado no volume".
- Com `EDGER_ACCESS_STATS=on` (EDG-218, ligado por padrão), as estatísticas de acesso por app ficam no volume, pelo prazo da opção. Ver "Estatísticas de acesso por app (EDG-218)".

### Console guardado no volume (EDG-43)

- Cada linha do console vai para `<primeira raiz>/.edger/console-logs/<app>/`, em arquivos (segmentos) de até 1 MiB, um objeto JSON por linha. A pasta tem o nome do app e um resumo do nome completo, para dois nomes parecidos nunca dividirem uma pasta.
- `EDGER_CONSOLE_LOGS_MAX_MB` (20, de 1 a 200) é a cota de um app, com todas as versões; `EDGER_CONSOLE_LOGS_DAYS` (7, de 1 a 90) é por quanto tempo uma linha fica. Valor inválido avisa e usa o padrão. Quando a cota enche, sai o segmento mais antigo daquele app, nunca o de outro.
- O que se guarda é o evento, não a linha crua: já sem os segredos conhecidos (EDG-64), com as linhas que anunciam segredo mascaradas e com no máximo 500 caracteres. Só o console vai para o disco; os eventos do EdgeR (`dispatch`, ciclo de vida) continuam em memória e na saída padrão. A linha de `dispatch` não ganhou a query nem o user-agent, que podem levar dado pessoal.
- Uma thread escreve, e ninguém espera por ela. A fila tem 8 MiB; o que não cabe, ou que o disco recusa, conta em `edger_saved_output_lost_lines_total`, e a linha seguinte daquele app diz quantas faltam em `droppedCount`. No desligamento o EdgeR espera até 200 ms pelas últimas; um `SIGKILL` perde o que está na fila.
- Cada instância escreve só nos seus segmentos, então a troca de uma instância por outra não precisa de trava, e a leitura junta os de todas em uma ordem só.
- `GET /api/admin/observability/output?worker=<nome>` lê do mais novo para o mais antigo: `version`, `level`, `search`, `sinceMs`, `untilMs`, `limit` (100, até 200) e `before` (o `nextCursor` da página anterior). Pede `observability:read` e o app no escopo da credencial; com a opção desligada responde `enabled: false`. Uma busca por vez: outra espera até 5 s e recebe 503 `SAVED_OUTPUT_BUSY`.
- Apagar o app não apaga as linhas dele: elas saem pelo prazo. A exportação de estado não as leva.

### Estatísticas de acesso por app (EDG-218)

- Com `EDGER_ACCESS_STATS=on` (ligado por padrão; só `off` desliga, um erro de digitação avisa e mantém ligado), toda resposta de um app do usuário que sai do `dispatch_worker` é contada, inclusive as de erro: requisições, bytes como saíram (depois da compressão), classes de status, o tempo até o cabeçalho da resposta, visitantes únicos e quatro listas curtas de chaves (caminhos, países, origens de referer, dispositivos). Os números ficam em `<primeira raiz>/.edger/access-stats.db` (SQLite, 0600, diário DELETE) por `EDGER_ACCESS_STATS_DAYS` dias (30, de 1 a 90; inválido avisa e usa 30).
- **Nada pessoal é gravado.** O endereço (do `CF-Connecting-IP`, senão o último item de `X-Forwarded-For`, senão o par da conexão) e o User-Agent viram só um hash de 64 bits por dia — HMAC-SHA256 com uma chave nova a cada dia UTC, guardada no próprio store, para dois processos baterem na mesma — e o visitante não é seguido entre dias. Endereço, User-Agent e cookies nunca vão para o arquivo nem para o log; bot não é visitante. O país só entra com `CF-IPCountry` válido (`XX`/`T1` não contam); a origem é o host do `Referer` que não seja o do próprio app; o dispositivo segue bot → tablet → mobile → desktop → other.
- Só entram na lista de caminhos os `GET` de `text/html` que responderam 2xx/3xx; o caminho guardado tem no máximo 200 bytes, cortado em fronteira de caractere. País, referer e dispositivo entram em toda resposta contada, erros e `POST` incluídos. Apps do núcleo (`cpanel`, `webide`), o plano de controle, a checagem de saúde, o warmup, o cron e o `invoke` não são contados, e o 404 de um nome que não é app também não.
- A visita nunca espera pelo disco: ela manda uma amostra por um canal bounded de 8.192 (`try_send`); o que não coube é descartado e conta em `edger_access_stats_dropped_total`. Uma thread própria soma as amostras em memória e escreve de 10 s em 10 s, e uma vez no desligamento (até 200 ms). Toda escrita é aditiva, em uma transação `IMMEDIATE`, e os registros do HyperLogLog são lidos, unidos e gravados dentro dela, então dois processos no mesmo volume (atualização, instância reserva) somam sem se apagarem.
- A gravação limpa as horas mais velhas que `days` a cada hora. Uma falha do store não chega na visita: um `warn` por minuto no máximo, os números de até 1 h ficam na memória e se tenta de novo; um arquivo danificado é renomeado para `access-stats.db.damaged` e um novo começa.
- `GET /api/admin/observability/access` responde o relatório: `range` `24h`/`7d`/`30d` (padrão 24h; 24, 168 pontos por hora, ou 30 pontos por dia, com visitantes só por dia e percentis `null` sem tráfego), filtro por `worker` (com `version`, que estreita os contadores, não as listas) e por `namespace`, `top` com no máximo 10 por lista e sem o resto escondido (`~rest`), `apps` com no máximo 50 só sem filtro de app, `recordedSince` `null` quando nada foi gravado. App nunca visitado responde zeros, não 404. Pede `observability:read` e o app no escopo da credencial, como `/observability/series`; com a opção desligada responde `enabled: false` com zeros, e um store que não se abre responde 503 `ACCESS_STATS_UNAVAILABLE`, nunca zeros. Toda resposta é `no-store`. A leitura tem seu turno (semáforo de 1) e roda fora das threads do runtime, com 5 s no máximo, pedindo a gravação do que está em memória antes.
- As listas guardam no máximo 500 chaves por app, dia e tipo; o que passa de 500 entra no `~rest`, que a rota não mostra. A exportação de estado não leva o arquivo.

### Log na saída padrão

- Quem registra uma linha só a deixa em uma fila; uma thread própria escreve na saída padrão (EDG-123). Se quem lê a saída para de ler, só essa thread espera: visitas, API do console, cron e passagem de líder seguem. Vale com e sem a feature `otel`.
- A fila tem no máximo 8.192 linhas e 8 MiB, o que vier primeiro, contando a linha em escrita. São constantes, sem variável. A linha que não cabe é descartada, e uma linha maior que 8 MiB nunca cabe.
- `edger_api_key_rate_limited_total{key_id}` (counter) em `/metrics` conta as requisições recusadas pelo limite de uso de cada key (EDG-63). A primeira recusa de cada minuto grava o evento `key.rate_limited` (`warn`), com o id da key e nunca o nome ou o segredo.
- `edger_log_dropped_lines_total` (counter, sem labels) em `/metrics` conta as linhas que não chegaram inteiras à saída: as que não couberam na fila e as que a saída recusou, por exemplo com o pipe fechado. O valor é do processo e zera quando ele reinicia. Um aumento diz que o log tem uma lacuna; os eventos do cPanel não passam por essa fila.
- Quando a escrita volta, sai uma linha `warn` com `dropped_lines`, o número de linhas descartadas desde o aviso anterior, depois das linhas anteriores à lacuna. Ela vai direto para a saída, seja qual for o filtro de log.
- Toda saída normal do processo (SIGTERM, SIGINT, erro na partida) escreve o que está na fila e espera no máximo 1 s por isso. `SIGKILL` perde o que ainda está na fila.
- As mensagens de limite de recurso de um processo de app também passam por aqui, com o nível `warn`; antes iam para a saída de erro. Uma escrita ainda vai direto para a saída de erro e pode esperar pelo leitor dela: a mensagem de pânico do Rust.

### Console dos workers

- stdout/stderr são drenados continuamente por tasks separadas.
- Cada linha aceita até 4 KiB; cada stream aceita até 100 linhas por segundo; a fila entre isolamento e orquestrador possui 1.024 entradas.
- Enqueue usa `try_send`: cliente lento ou fila cheia nunca aplica backpressure ao subprocesso. Drops são somados e associados ao próximo registro aceito.
- ANSI, controles, UTF-8 inválido, tokens e caminhos locais conhecidos são removidos ou redigidos antes de entrar no store.
- Cada registro carrega namespace, worker, versão, process ID e stream. Recycle aloca novo process ID.
- A captura é habilitada por padrão e pode ser desativada com `EDGER_CONSOLE_LOGS_ENABLED=false`; desativada, mantém stdout descartado e apenas o tail interno de stderr para diagnóstico de falha.

### Release e lifecycle

- Release configurado produz `release.started` e termina em `release.succeeded`, `release.failed` ou `release.skipped`; comando, env e stderr não entram no envelope.
- Drain produz `process.drain.started`, `process.drain.completed` ou `process.drain.timed_out`, seguido de `process.terminated`.
- Disable persistido libera os processos da versão pelo mesmo drain limitado do recycle e retorna `recycled`; falha de persistência não fecha processos. O mutual disable do cPanel libera todas as versões afetadas. O pool consulta o enabled atual antes de proteger o piso no TTL ou repô-lo, sem recriar versão desabilitada. Enable continua agendando prewarm em background (`prewarm: "scheduled"`).
- O ACK de shutdown diferencia promises registradas de timeout real. Contagem, duração, causa e process ID ficam disponíveis quando conhecidos.
- TTL, max requests, ephemeral, erro crítico, recycle de stream e shutdown global usam o mesmo produtor bounded.
- ANSI/controle, bytes inválidos e padrões sensíveis passam por sanitização/truncamento central.

### Consulta e live tail

- A API paginada e o SSE aceitam os mesmos filtros allowlisted por worker, versão, processo, source, level, outcome, status, request ID e trace ID.
- A rota global é `/cpanel/observability/logs`; rotas por versão permanecem em `/cpanel/workers/{worker}/{version}/logs`.
- Filtros e o evento selecionado são serializados na URL. Refresh, back/forward e compartilhamento preservam o contexto.
- O SSE exige `x-api-key`; por isso o cliente usa `fetch` streaming em vez de `EventSource`. O store é a autoridade e o broadcast bounded serve apenas para wake-up.
- O cliente começa pausado, deduplica por ID, mantém no máximo 200 linhas vivas e declara cursor expirado como gap, sem replay ilimitado.

### Séries e telas do cPanel

- A rota global `/cpanel/observability` combina snapshots de `/metrics/stats` com séries do store local; `/cpanel/observability/logs` continua sendo o explorador global.
- O workspace versionado usa `/cpanel/workers/{worker}/{version}/observability`, `/files` e `/logs`; refresh, back/forward e deep links preservam a seção.
- A série é calculada no servidor somente sobre eventos `dispatch`, filtrada por `namespace`, `worker` e `version`, com `requestCount`, `errorCount` e p95 por bucket.
- Janelas são limitadas entre 30 segundos e 15 minutos; buckets entre 5 e 60 segundos. `partialWindow=true` informa restart recente ou eviction dentro da janela.
- Request rate no cPanel usa janela móvel de 60 segundos; charts mostram buckets observados. O último snapshot confiável permanece visível com estado `stale` se uma atualização falhar.
- A lista de atenção ordena erros, health passivo, timeout/rejeição e latência. O popover limita altura, fecha por clique externo/Escape e navega para sinais/logs relevantes.

### Health passivo e probe opcional

- Routing (`Default`, `Enabled`, `Disabled`), processo (`Cold`, `Idle`, `Active`, `Terminating`) e confiabilidade recente (`Unobserved`, `Healthy`, `Degraded`, `Failing`) são dimensões distintas.
- Health passivo usa apenas outcomes de tráfego real numa janela de cinco minutos. O header sintético `x-edger-health-check` exclui probes dos contadores e das amostras passivas.
- Manifestos podem declarar `healthCheck.path`, `method` (`GET`/`HEAD`), `mode` (`manual`/`on-deploy`) e `timeout` entre 100 ms e 10 s.
- O endpoint manual exige `workers:invoke` e o app no escopo da chave, emite evento `health_check` sanitizado e não altera routing. O modo on-deploy mantém o candidato fora do roteamento até sucesso; falha remove índice e pacote do disco para não reaparecer após restart/rescan.
- Não existe scheduler de probe: worker sem `healthCheck` nunca recebe request artificial e checks explícitos não funcionam como keep-alive.

### OTEL

- OTLP é compilado pela feature Cargo `otel` e ativado por `EDGER_OTEL_ENABLED=true` mais `OTEL_EXPORTER_OTLP_ENDPOINT`.
- `OTEL_EXPORTER_OTLP_PROTOCOL` aceita `grpc` e `http/protobuf`; traces usam `/v1/traces` e logs/eventos `/v1/logs` no transporte HTTP.
- `OTEL_TRACES_SAMPLER` aceita `always_on`, `always_off`, `traceidratio` e variantes `parentbased_*`; razão inválida fora de 0–1 falha cedo.
- Traces e logs/eventos sanitizados formam o primeiro corte; Prometheus e `/metrics/stats` continuam as superfícies primárias de métricas.
- O propagador W3C Trace Context extrai `traceparent` válido no ingresso, preserva parent/child no dispatch e mantém request ID independente.
- Exporters usam processors assíncronos bounded. Collector indisponível não substitui nem bloqueia o store local; falha é observável no flush e `EDGER_OTEL_REQUIRED=true` torna configuração/init inválida fatal.
- Resource mínimo: `service.name=edger` e `service.version`. Headers arbitrários, bodies, secrets e paths locais não entram no payload exportado.

### Helm e Rancher

- O chart em `charts/edger` mantém `otel.enabled=false` por default e exige endpoint somente quando habilitado.
- `questions.yaml` expõe protocolo, sampler, razão, required e referência a Secret existente para `OTEL_EXPORTER_OTLP_HEADERS`; nenhum token literal entra no ConfigMap.
- Rollback operacional é definir `otel.enabled=false`; isso não remove logs, séries, health ou live tail do cPanel.
- O cPanel não apresenta uma aba `Settings` fictícia nem declara exporter `healthy` sem telemetria real do SDK. Saúde detalhada do exporter/Collector fica no stack externo até existir contrato local verificável de success/drop.

## Ownership

- Epic 21.03: envelope e store.
- Epic 21.04: séries curtas e detalhe.
- Epic 21.05/21.06: consulta e live tail.
- Epic 21.07: console seguro.
- Epic 21.08: OTLP e contexto distribuído.
- Epic 21.09: Helm/Rancher e matriz off/on/config inválida; dashboard de saúde do Collector continua fora do produto essencial.

## Verification contract

- Testes negativos de secrets/headers/bodies.
- Testes de flood, queue cheia, cliente lento, reconnect e shutdown.
- Builds com feature OTEL desligada e ligada.
- Receiver local comprova correlação entre trace e logs/eventos.
- Métricas validam ausência de labels de alta cardinalidade.
- Jornada Browser comprova `View logs`, filtros persistidos no URL, refresh e consulta sem Collector/OTLP.
