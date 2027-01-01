---
id: sign-in-and-out
name: Entrar no console e encerrar a sessão
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - A senha do usuário `root` foi semeada e a chave root é conhecida
  - Nenhuma sessão aberta na aba
goal: "Entrar no console só com a credencial certa e ter certeza de que sair encerra a sessão."
start: "Nenhuma sessão aberta na aba."
result: "Credencial errada nunca abre o console, e sair encerra a sessão no navegador e no servidor."
files:
  - workers/core/cpanel/src/components/login.tsx
  - workers/core/cpanel/src/lib/api.ts
surfaces:
  - "operation:GET /api/admin/session"
  - "operation:GET /api/admin/login-options"
  - "operation:POST /api/admin/login"
  - "operation:POST /api/admin/logout"
---

## User goal

Entrar no console só com a credencial certa e ter certeza de que sair encerra a sessão.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **abra o console** → a página Admin access pede Username e Password, e o menu Account não existe.
2. **clique em Sign in with token, preencha Token com uma chave errada e clique em Sign in** → aparece `Invalid token.` junto do campo Token, com `aria-invalid` nele, e o console não abre.
3. **preencha Username com `root`, Password com uma senha errada e clique em Sign in** → aparece `Invalid username or password.` junto do campo Password, com `aria-invalid` nele, e o console não abre.
4. **troque Password pela senha certa e clique em Sign in** → o console abre, com o menu Account e a seção Applications.
5. **recarregue a página** → a sessão continua aberta.
6. **abra Account e clique em Log out** → a página de entrada volta.
7. **recarregue a página** → a página de entrada continua, e a API recusa a sessão antiga com 401.
8. **entre com a chave root em Sign in with token, clique em Log out e recarregue a página** → a página de entrada continua: o console esqueceu a chave.
9. **entre de novo e recarregue a página enquanto o EdgeR não responde, responde 500 ou está fora de alcance** → aparece `The console did not open` com o motivo (sem resposta, depois de 30 s), e a sessão fica guardada; Try again, ou a tentativa automática, abre o console quando o EdgeR volta, e Log out leva à página de entrada.
10. **recarregue a página com uma credencial que o EdgeR recusa** → a página de entrada volta com `Sign in again. EdgeR refused your credential.`.

## Expected result

Credencial errada nunca abre o console. Sair encerra a sessão no navegador e no servidor. Um EdgeR que falha ou não responde nunca encerra a sessão.
