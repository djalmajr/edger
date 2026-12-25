---
id: permissions-by-profile
name: Ver e fazer só o que o perfil permite
persona:
  - root
  - usuário operador
  - chave restrita a um app
entry: "http://127.0.0.1:19080/cpanel"
preconditions:
  - EdgeR em execução no entry point
  - Um app `shop` com as versões 1.0.0 e 1.1.0 e um app `blog`
  - Uma chave de API com `workers:read`, `workers:toggle` e `workers:install`, restrita ao app `shop`
---

## User goal

Dar a cada pessoa ou automação só o acesso necessário, sem depender do que a tela esconde.

## Steps (each step is a UI ACTION + the expected result)

1. No entry point, **entre com a chave root, abra Workers e Worker actions da 1.0.0 de `shop`** → todas as seções aparecem, com Deploy app e todas as ações.
2. **abra Users, clique em New user e crie `operator-01` com `workers:read` e `workers:toggle`** → o usuário aparece na lista como Active; depois saia.
3. **entre como `operator-01` com a senha temporária** → o console exige uma senha nova antes de mostrar qualquer dado, e abre depois da troca.
4. **abra Workers e Worker actions da 1.0.0 de `shop`** → só Overview e Workers existem no menu, não há Deploy app e a única ação é Disable version.
5. **clique em Disable version** → a versão aparece como Disabled e deixa de responder.
6. **chame a API com a sessão do operador para publicar, trocar a padrão, apagar, ler eventos, chaves e usuários** → todas as chamadas recebem 403 e nada muda; depois saia.
7. **entre com a chave restrita e abra Workers** → só `shop` aparece na lista, e só Overview e Workers no menu.
8. **habilite a 1.0.0 de `shop`** → ela volta a responder.
9. **chame a API com a chave restrita para mexer em `blog`, publicar outro app, trocar a padrão e ler chaves** → `blog` responde 404, como um app que não existe, as outras recebem 403, e nada muda.

## Expected result

Cada perfil vê e faz só o que recebeu, e a API recusa com a mesma credencial o que a tela esconde.
