# Um segundo processo pronto (EDG-164)

`EDGER_SPARE=on` mantém um segundo processo do EdgeR carregado. Quando o primeiro cai ou trava, o
segundo assume, e a porta não fecha. O padrão é `off`: um processo só, como sempre. Só funciona no
Linux: em outro sistema, `on` encerra o início com uma mensagem. Outro valor gera um `warn` e vale
como `off`.

A opção protege da queda do **processo** (erro, morte por memória, travamento). Não protege da
queda do contêiner, da máquina ou do volume, e não é uma segunda réplica.

## Três processos

| Processo | O que faz |
|---|---|
| guardião | É o que você inicia (o PID 1 do contêiner). Abre a porta, inicia os outros dois e cuida deles. Não lê o volume, não abre banco e não atende visitas |
| ativo | É o EdgeR de sempre |
| reserva | Carrega os mesmos apps, com os mesmos `minProcesses`, e espera. Não aceita conexões, não tenta a trava de líder e não executa cron, fila, alarme nem app do workerd com dados |

O ativo começa primeiro, e a reserva só quando ele está pronto: `release` e prewarm não rodam duas
vezes ao mesmo tempo. No log, toda linha termina com `instance=guardian` ou com o número da
instância.

## Quando o ativo cai

1. O guardião vê na hora e encerra o que ele deixou rodando: apps, bundle e `release`.
2. A reserva recebe a ordem de assumir. Ela pega a trava de líder, lê de novo o estado do volume,
   como a espera de uma atualização já faz, e só então aceita conexões. Assim, nenhuma visita recebe
   o que valia antes da última alteração, dentro do limite de 5 s descrito abaixo.
3. Outro processo começa como a nova reserva depois de 1 s. A espera dobra, até 30 s, enquanto a
   nova reserva não ficar pronta.

As conexões novas esperam nesse intervalo. O que se perde:

- os pedidos que o processo morto já tinha recebido e os streams abertos nele (SSE);
- a conexão ociosa que um cliente mantinha com ele: quem a usa de novo encontra a conexão fechada.

Limites da tomada:

- Ela segura as conexões por no máximo 5 s, contados da queda. Depois disso a reserva atende com o
  que tinha carregado e registra um `warn`; as alterações da administração respondem 503
  `EDGER_STANDBY` até o estado ser lido.
- Se outra instância tem a trava (dois Pods numa atualização), a reserva também relê o estado antes
  de atender, com o mesmo limite, e fica em espera: não executa `release` nem cron. O que o líder
  mudar depois disso ela só vê quando liderar, como qualquer instância em espera.
- Um app alterado depois do início da reserva começa de novo na tomada: a primeira visita paga o
  início a frio.
- Um `release` em curso é encerrado e roda de novo na tomada. Escreva o comando de modo que possa
  se repetir.
- Os contadores de `/metrics`, os eventos e o log ao vivo ficam na memória de cada processo, e
  recomeçam no que assume.

Se os dois caem e nenhum está pronto, o guardião sai com erro e o Kubernetes reinicia o contêiner. Uma
reserva que saiu para devolver memória não conta como falha: outro ativo começa em no máximo 1 s.

## Travamento

O guardião pergunta `GET /livez` pela porta a cada segundo. Depois de 10 s sem nenhuma resposta, ele
encerra o ativo e a reserva assume. Isso acontece **só com a reserva pronta**, e no máximo uma vez a
cada 5 minutos, para que uma máquina lenta não vire troca atrás de troca. Sem reserva, ele só
registra um `warn` e deixa a decisão para as probes do Kubernetes.

A contagem só vale depois da primeira resposta de cada instância. Uma que o guardião nunca alcançou
gera um único `warn` e nunca é encerrada por isso. Com `EDGER_BIND=::`, ele tenta `::1` e depois
`127.0.0.1`.

Essas perguntas contam em `edger_http_requests_total`.

## Encerramento

O `SIGTERM` ou o `SIGINT` vai para o guardião. A reserva termina na hora. O ativo termina pelo
caminho de sempre, nos mesmos prazos, e o guardião sai com o código dele. Se o próprio guardião
morre, o kernel encerra as duas instâncias e os processos Deno e workerd delas, o bundler incluído.

## Memória

Os dois processos e os apps deles dividem a memória do contêiner: com `minProcesses`, conte cada app
duas vezes. Sob pressão, a reserva cede primeiro:

- acima de 85% do limite, ela encerra os próprios apps, do maior para o menor, e depois sai;
- acima de 90%, o ativo pede ao guardião que encerre a reserva, se ela ainda estiver lá, antes de
  encerrar um app seu.

Ela volta depois de 30 s, e cada vez mais tarde, até 5 minutos. Se o ativo cair nesse tempo, outro
ativo começa em 1 s, e a reserva continua esperando a vez dela. Até lá não há reserva: acompanhe
`edger_spare_ready`. A espera vale também quando a reserva já estava saindo por memória no momento
em que o ativo caiu. Um app acima do próprio `memoryMb` continua sendo encerrado, nos dois
processos.

## O que acompanhar

- `edger_spare_ready` em `/metrics`: 1 quando há um processo carregado que pode assumir agora. A
  linha não existe sem a opção. Crie um alerta para quando ficar em 0.
- O evento `instance.takeover`: `code` é `crash` ou `hang`, `outcome` é `completed` ou `timed_out` (o
  limite de 5 s), e `durationMs` conta desde a queda.

## No chart

`spare.enabled: true` liga a opção (padrão `false`). Antes, confira o limite de memória, como diz a
seção "Memória". As probes do chart já servem.

## O que o contêiner precisa

- O guardião deve ser o processo que recebe os sinais do contêiner.
- A porta abre antes de a primeira instância ficar pronta: durante o início, uma conexão espera em
  vez de ser recusada. Use probes HTTP, e não TCP.
- Uma `livenessProbe` que desiste em menos de 15 s no total reinicia o contêiner antes de o guardião
  trocar um processo travado.
- `terminationGracePeriodSeconds` não muda.

## Limites

- Se o ativo cai sem nenhuma reserva iniciada, outro começa em no máximo 1 s, mesmo que a reserva
  estivesse esperando para voltar. Se a reserva ainda estava carregando, ela assume quando ficar
  pronta. Nos dois casos a porta continua aberta, e as visitas esperam o tempo de um início.
- O código de um app com `minProcesses` roda nos dois processos o tempo todo. Um temporizador do
  próprio app (`setInterval`, por exemplo) roda em dobro; o cron do manifesto, não.
- Um processo que o kernel não consegue encerrar em 1 s não segura a tomada: um `warn` diz quantos
  ficaram.
- Fora de um contêiner, um `release` em curso sobrevive à morte do próprio guardião. No contêiner, o
  fim do guardião é o fim de tudo.

Prova: `crates/edger-orchestrator/tests/spare_instance.rs` e `spare_workerd_e2e.rs`, e os testes de
`spare.rs`, `instance.rs` e `memory_guard.rs`.
