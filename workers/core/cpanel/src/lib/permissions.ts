// The one list of the permissions (EDG-221): the group and the text of each
// one. PERMISSION_CATALOG in lib/api.ts stays the order and the source of the
// codes; this file only says what each code means to a person, in the three
// languages of the console. A test fails when a code has no text or no group.

import type { Locale } from "./i18n";
import { fill, translate, type TranslationKey } from "./i18n";

/** The text of one thing, in each language of the console. */
export type PermissionText = Record<Locale, string>;

export type PermissionEntry = {
  code: string;
  /** What the box says in the forms: short, because the group names the rest. */
  short: PermissionText;
  /** What the badge says outside the forms: the name says of what. */
  full: PermissionText;
};

export type PermissionGroup = {
  id: "apps" | "files" | "secrets" | "other";
  name: PermissionText;
  items: PermissionEntry[];
};

export const PERMISSION_GROUPS: readonly PermissionGroup[] = [
  {
    id: "apps",
    name: {
      "pt-BR": "Aplicações",
      "en-US": "Applications",
      "es-ES": "Aplicaciones",
    },
    items: [
      {
        code: "workers:read",
        short: { "pt-BR": "Ver", "en-US": "View", "es-ES": "Ver" },
        full: {
          "pt-BR": "Ver aplicações",
          "en-US": "View applications",
          "es-ES": "Ver aplicaciones",
        },
      },
      {
        code: "workers:install",
        short: {
          "pt-BR": "Publicar",
          "en-US": "Publish",
          "es-ES": "Publicar",
        },
        full: {
          "pt-BR": "Publicar aplicações",
          "en-US": "Publish applications",
          "es-ES": "Publicar aplicaciones",
        },
      },
      {
        code: "workers:promote",
        short: {
          "pt-BR": "Trocar de versão",
          "en-US": "Switch version",
          "es-ES": "Cambiar de versión",
        },
        full: {
          "pt-BR": "Trocar a versão das aplicações",
          "en-US": "Switch application versions",
          "es-ES": "Cambiar la versión de las aplicaciones",
        },
      },
      {
        code: "workers:toggle",
        short: {
          "pt-BR": "Ligar e desligar",
          "en-US": "Enable and disable",
          "es-ES": "Activar y desactivar",
        },
        full: {
          "pt-BR": "Ligar e desligar aplicações",
          "en-US": "Enable and disable applications",
          "es-ES": "Activar y desactivar aplicaciones",
        },
      },
      {
        code: "workers:invoke",
        short: { "pt-BR": "Chamar", "en-US": "Invoke", "es-ES": "Llamar" },
        full: {
          "pt-BR": "Chamar aplicações",
          "en-US": "Invoke applications",
          "es-ES": "Llamar aplicaciones",
        },
      },
      {
        code: "workers:delete",
        short: {
          "pt-BR": "Excluir",
          "en-US": "Delete",
          "es-ES": "Eliminar",
        },
        full: {
          "pt-BR": "Excluir aplicações",
          "en-US": "Delete applications",
          "es-ES": "Eliminar aplicaciones",
        },
      },
    ],
  },
  {
    id: "files",
    name: {
      "pt-BR": "Arquivos",
      "en-US": "Files",
      "es-ES": "Archivos",
    },
    items: [
      {
        code: "files:read",
        short: {
          "pt-BR": "Ver arquivos",
          "en-US": "View files",
          "es-ES": "Ver archivos",
        },
        full: {
          "pt-BR": "Ver arquivos das aplicações",
          "en-US": "View application files",
          "es-ES": "Ver archivos de las aplicaciones",
        },
      },
      {
        code: "files:write",
        short: {
          "pt-BR": "Alterar arquivos",
          "en-US": "Change files",
          "es-ES": "Cambiar archivos",
        },
        full: {
          "pt-BR": "Alterar arquivos das aplicações",
          "en-US": "Change application files",
          "es-ES": "Cambiar archivos de las aplicaciones",
        },
      },
      {
        code: "files:delete",
        short: {
          "pt-BR": "Excluir arquivos",
          "en-US": "Delete files",
          "es-ES": "Eliminar archivos",
        },
        full: {
          "pt-BR": "Excluir arquivos das aplicações",
          "en-US": "Delete application files",
          "es-ES": "Eliminar archivos de las aplicaciones",
        },
      },
    ],
  },
  {
    id: "secrets",
    name: {
      "pt-BR": "Segredos",
      "en-US": "Secrets",
      "es-ES": "Secretos",
    },
    items: [
      {
        code: "secrets:read",
        short: {
          "pt-BR": "Ver nomes",
          "en-US": "View names",
          "es-ES": "Ver nombres",
        },
        full: {
          "pt-BR": "Ver nomes dos segredos",
          "en-US": "View secret names",
          "es-ES": "Ver nombres de los secretos",
        },
      },
      {
        code: "secrets:write",
        short: {
          "pt-BR": "Alterar",
          "en-US": "Change",
          "es-ES": "Cambiar",
        },
        full: {
          "pt-BR": "Alterar segredos",
          "en-US": "Change secrets",
          "es-ES": "Cambiar secretos",
        },
      },
      {
        code: "secrets:bind",
        short: {
          "pt-BR": "Ligar ao cofre externo",
          "en-US": "Link to external vault",
          "es-ES": "Enlazar al cofre externo",
        },
        full: {
          "pt-BR": "Ligar segredos ao cofre externo",
          "en-US": "Link secrets to the external vault",
          "es-ES": "Enlazar secretos al cofre externo",
        },
      },
      {
        code: "secrets:rotate",
        short: {
          "pt-BR": "Trocar e reiniciar",
          "en-US": "Rotate and restart",
          "es-ES": "Rotar y reiniciar",
        },
        full: {
          "pt-BR": "Trocar segredos e reiniciar",
          "en-US": "Rotate secrets and restart",
          "es-ES": "Rotar secretos y reiniciar",
        },
      },
    ],
  },
  {
    id: "other",
    name: {
      "pt-BR": "Outros",
      "en-US": "Other",
      "es-ES": "Otros",
    },
    items: [
      {
        code: "observability:read",
        short: {
          "pt-BR": "Métricas e logs",
          "en-US": "Metrics and logs",
          "es-ES": "Métricas y registros",
        },
        full: {
          "pt-BR": "Ver métricas e logs",
          "en-US": "View metrics and logs",
          "es-ES": "Ver métricas y registros",
        },
      },
      {
        code: "keys:manage",
        short: {
          "pt-BR": "Gerenciar chaves",
          "en-US": "Manage keys",
          "es-ES": "Gestionar claves",
        },
        full: {
          "pt-BR": "Gerenciar chaves de API",
          "en-US": "Manage API keys",
          "es-ES": "Gestionar claves de API",
        },
      },
    ],
  },
];

const ENTRY_BY_CODE: ReadonlyMap<string, PermissionEntry> = new Map(
  PERMISSION_GROUPS.flatMap((group) => group.items.map((item) => [item.code, item])),
);

/** The entry of one code, or `undefined` for a code the console does not know. */
export function permissionEntry(code: string): PermissionEntry | undefined {
  return ENTRY_BY_CODE.get(code);
}

/**
 * The name of a permission outside the forms: the full text, because the name
 * has to say of what. A code the console does not know is shown as it came.
 */
export function permissionLabel(locale: Locale, code: string): string {
  if (code === "*") return translate(locale, "permissions.star");
  const entry = ENTRY_BY_CODE.get(code);
  return entry ? entry.full[locale] : code;
}

/**
 * The one way a message names a permission: the full text, with the code
 * after it — "Ver métricas e logs" (observability:read). A code the console
 * does not know is named as it came.
 */
export function permissionPhrase(locale: Locale, code: string): string {
  const entry = ENTRY_BY_CODE.get(code);
  return entry ? `"${entry.full[locale]}" (${code})` : code;
}

/** Why the account cannot be here, naming the permission with its text and code. */
export function missingPermission(
  locale: Locale,
  t: (key: TranslationKey) => string,
  permission: string,
): string {
  return fill(t("access.missing"), {
    permission: permissionPhrase(locale, permission),
  });
}
