---
id: sign-in-and-out
name: Entrar no console e encerrar a sessão
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - A senha do usuário `root` foi semeada e a chave root é conhecida
  - Nenhuma sessão aberta na aba
---

## User goal

Entrar no console só com a credencial certa e ter certeza de que sair encerra a sessão.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **abra o console** → a página Admin access pede Username e Password, e o menu Account não existe.
2. **clique em Sign in with token, preencha Token com uma chave errada e clique em Sign in** → aparece `Invalid token.` e o console não abre.
3. **preencha Username com `root`, Password com uma senha errada e clique em Sign in** → aparece `Invalid username or password.` e o console não abre.
4. **troque Password pela senha certa e clique em Sign in** → o console abre, com o menu Account e a seção Workers.
5. **recarregue a página** → a sessão continua aberta.
6. **abra Account e clique em Log out** → a página de entrada volta.
7. **recarregue a página** → a página de entrada continua, e a API recusa a sessão antiga com 401.
8. **entre com a chave root em Sign in with token, clique em Log out e recarregue a página** → a página de entrada continua: o console esqueceu a chave.

## Expected result

Credencial errada nunca abre o console. Sair encerra a sessão no navegador e no servidor.
