---
id: layout-resizing-and-responsive
name: Usar o workbench em janelas largas e estreitas
reference: planning/edger/epics/22-core-workers-webide/08-reference-workbench-layout.md
persona: ui-ux-responsive-auditor
entry: "http://127.0.0.1:19080/webide"
preconditions:
  - EdgeR em execução no entry point
  - O Browser permite redimensionar o viewport
  - Existe um projeto com preview e footer visíveis
---

## User goal

Saber o que a WebIDE mostra em cada largura de janela e continuar sem perder o
rascunho.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, com viewport de 1280 px, **abra o projeto preparado** → Explorer, editor, Preview e footer aparecem, sem rolagem horizontal da página. As medidas são fixas: não há divisor para arrastar.
2. **escreva no editor e reduza a janela para 700 px** → as mesmas regiões continuam no lugar; o editor fica estreito ao lado do Preview.
3. **clique em Hide preview e em Hide panel** → o editor ocupa a área do Preview e a do footer; Show preview e Show panel trazem os dois de volta.
4. **reduza a janela para 390 px** → no lugar do editor, do Preview e do footer aparece `The editor needs a wider window, of 640 px or more.`; Hide preview e Hide panel somem do header, também para o Tab; o resto do header, o Explorer e a busca continuam, sem rolagem horizontal da página.
5. **pressione Ctrl/Cmd+Shift+F** → a busca abre com o input focado, e o aviso continua.
6. **volte ao viewport de 1280 px** → as regiões voltam, com o texto que foi escrito, e o aviso some.

## Expected result

A partir de 640 px o editor aparece sempre. Abaixo disso, a tela diz que precisa
de uma janela mais larga, e nada do projeto se perde.
