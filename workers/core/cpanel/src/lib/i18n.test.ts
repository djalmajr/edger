import { describe, expect, it } from "vitest";

import {
  fill,
  messages,
  normalizeLocale,
  type TranslationKey,
  translate,
  translatePlural,
} from "./i18n";

describe("cPanel i18n", () => {
  it("normalizes supported browser locale aliases", () => {
    expect(normalizeLocale("pt-BR")).toBe("pt-BR");
    expect(normalizeLocale("pt")).toBe("pt-BR");
    expect(normalizeLocale("en-GB")).toBe("en-US");
    expect(normalizeLocale("es-MX")).toBe("es-ES");
  });

  it("falls back to Portuguese for unsupported locales", () => {
    expect(normalizeLocale("fr-FR")).toBe("pt-BR");
  });

  it("translates the authenticated shell", () => {
    expect(translate("pt-BR", "nav.workers")).toBe("Workers");
    expect(translate("en-US", "account.logout")).toBe("Log out");
    expect(translate("es-ES", "preferences.theme.dark")).toBe("Oscuro");
  });

  it("keeps every key present in all three locales", () => {
    const locales: Array<"pt-BR" | "en-US" | "es-ES"> = [
      "pt-BR",
      "en-US",
      "es-ES",
    ];
    const pt = Object.keys(messages["pt-BR"]).sort();
    for (const locale of locales) {
      expect(Object.keys(messages[locale]).sort()).toEqual(pt);
    }
    // A missing key must never surface as an undefined string.
    for (const locale of locales) {
      for (const key of pt as TranslationKey[]) {
        expect(translate(locale, key)).toBeTruthy();
      }
    }
  });

  it("translates the admin login screen in each locale", () => {
    expect(translate("pt-BR", "auth.title")).toBe("Acesso administrativo");
    expect(translate("en-US", "auth.title")).toBe("Admin access");
    expect(translate("es-ES", "auth.title")).toBe("Acceso administrativo");
    expect(translate("pt-BR", "auth.description")).toBe(
      "Entre com usuário e senha do console.",
    );
    expect(translate("pt-BR", "auth.rootSeeded")).toBe(
      "Root é seedado no primeiro boot.",
    );
    expect(translate("en-US", "auth.rootSeeded")).toBe(
      "Root is seeded on first boot.",
    );
    expect(translate("pt-BR", "auth.username")).toBe("Usuário");
    expect(translate("pt-BR", "auth.password")).toBe("Senha");
    expect(translate("pt-BR", "auth.enter")).toBe("Entrar");
    expect(translate("en-US", "auth.enter")).toBe("Sign in");
    expect(translate("es-ES", "auth.enter")).toBe("Entrar");
    expect(translate("pt-BR", "auth.enterWithToken")).toBe("Entrar com token");
    expect(translate("en-US", "auth.enterWithToken")).toBe(
      "Sign in with token",
    );
    expect(translate("pt-BR", "auth.invalidCredentials")).toBe(
      "Usuário ou senha inválidos.",
    );
    expect(translate("en-US", "auth.invalidCredentials")).toBe(
      "Invalid username or password.",
    );
    expect(translate("pt-BR", "auth.rateLimited")).toContain("Muitas tentativas");
    expect(translate("pt-BR", "auth.unavailable")).toContain("indisponível");
    expect(translate("pt-BR", "auth.networkError")).toContain("conexão");
    expect(translate("pt-BR", "auth.loginFailed")).toContain("entrar");
    expect(translate("pt-BR", "auth.tokenInvalid")).toContain("Token");
    // The three copy states: confirmed seed, explicit passwords-off, and the
    // neutral token sentence (also the unknown/malformed fallback).
    expect(translate("pt-BR", "auth.passwordUnavailable")).toBe(
      "O login por senha ainda não está disponível. Entre com token.",
    );
    expect(translate("en-US", "auth.passwordUnavailable")).toBe(
      "Password sign-in is not available yet. Sign in with a token.",
    );
    expect(translate("es-ES", "auth.passwordUnavailable")).toBe(
      "El inicio de sesión con contraseña aún no está disponible. Entre con token.",
    );
    expect(translate("pt-BR", "auth.alsoWithToken")).toBe(
      "Você também pode entrar com token.",
    );
    expect(translate("en-US", "auth.alsoWithToken")).toBe(
      "You can also sign in with a token.",
    );
    expect(translate("es-ES", "auth.alsoWithToken")).toBe(
      "También puede entrar con token.",
    );
    // The copy must never promise password setup through the token.
    expect(translate("pt-BR", "auth.passwordUnavailable")).not.toContain(
      "configurar",
    );
    expect(translate("en-US", "auth.passwordUnavailable")).not.toContain(
      "set a password",
    );
    expect(translate("es-ES", "auth.passwordUnavailable")).not.toContain(
      "configurar",
    );
    expect(translate("pt-BR", "auth.alsoWithToken")).not.toContain(
      "configurar",
    );
    expect(translate("es-ES", "auth.rootSeeded")).toBe(
      "La cuenta root se crea en el primer arranque.",
    );
  });

  it("explains the console user management and own-password copy", () => {
    expect(translate("pt-BR", "nav.users")).toBe("Usuários");
    expect(translate("en-US", "nav.users")).toBe("Users");
    expect(translate("es-ES", "nav.users")).toBe("Usuarios");
    expect(translate("en-US", "users.noManagement")).toBe(
      "Only the root user can manage users.",
    );
    expect(translate("pt-BR", "users.noManagement")).toBe(
      "Somente o usuário root gerencia usuários.",
    );
    expect(translate("es-ES", "users.noManagement")).toBe(
      "Solo el usuario root gestiona usuarios.",
    );
    expect(translate("en-US", "access.missing")).toBe(
      "This account does not have the {permission} permission. An administrator can grant it.",
    );
    expect(translate("en-US", "sessions.noManagement")).toBe(
      "Only the root user can manage sessions.",
    );
    expect(translate("en-US", "settings.noManagement")).toBe(
      "Only the root user can view settings.",
    );
    for (const locale of ["pt-BR", "en-US", "es-ES"] as const) {
      for (const key of [
        "access.missing",
        "users.noManagement",
        "sessions.noManagement",
        "settings.noManagement",
      ] as TranslationKey[]) {
        expect(translate(locale, key)).not.toContain("operador");
        expect(translate(locale, key)).not.toContain("operator");
        expect(translate(locale, key)).not.toContain("principal root");
      }
    }
    expect(translate("en-US", "users.delete.description")).toContain(
      "cannot be undone",
    );
    expect(translate("pt-BR", "users.disable.description")).toContain(
      "revogadas",
    );
    expect(translate("en-US", "users.reset.description")).toContain("revokes");
    expect(translate("en-US", "users.invalidUsername")).toContain(
      "no leading punctuation",
    );
    expect(translate("en-US", "users.invalidPassword")).toContain("12 to 128");
    expect(translate("pt-BR", "account.changePassword")).toBe("Alterar senha");
    expect(translate("en-US", "account.changePassword")).toBe("Change password");
    expect(translate("es-ES", "account.changePassword")).toBe(
      "Cambiar contraseña",
    );
    expect(
      translate("en-US", "account.changePassword.invalidCurrent"),
    ).toContain("not valid");
    // The own-password copy must say a fresh login can be required.
    expect(translate("en-US", "account.changePassword.description")).toContain(
      "new login",
    );
  });

  it("explains host availability and session cohorts in each locale", () => {
    expect(translate("pt-BR", "routing.lead")).toContain("não autentica");
    expect(translate("en-US", "routing.lead")).toContain("does not authenticate");
    expect(translate("es-ES", "routing.lead")).toContain("No autentica");
    expect(translate("pt-BR", "routing.splitHint")).toContain("80/20");
    expect(translate("en-US", "routing.splitHint")).toContain("80/20");
    expect(translate("es-ES", "routing.splitHint")).toContain("80/20");
    expect(translate("en-US", "routing.confirmDeleteBody")).toContain(
      "not an empty tenant list",
    );
    const routingFlagsPt = translate("pt-BR", "routing.flags");
    expect(routingFlagsPt).toContain("setup Rancher");
    expect(routingFlagsPt).toContain("restrição por tenant");
    expect(routingFlagsPt).toContain("divisão por peso");
    expect(routingFlagsPt).toContain("só afeta requisições");
    expect(routingFlagsPt).toContain("opção de roteamento ponderado está ligada");

    const routingFlagsEn = translate("en-US", "routing.flags");
    expect(routingFlagsEn).toContain("Rancher or installation setup");
    expect(routingFlagsEn).toContain("Tenant restrictions affect requests only");
    expect(routingFlagsEn).toContain("Weighted routing affects requests only");
    expect(routingFlagsEn).toContain("option is enabled");

    const routingFlagsEs = translate("es-ES", "routing.flags");
    expect(routingFlagsEs).toContain("setup Rancher");
    expect(routingFlagsEs).toContain("restricción por tenant");
    expect(routingFlagsEs).toContain("enrutamiento ponderado");
    expect(routingFlagsEs).toContain("solo afecta las peticiones");
    expect(routingFlagsEs).toContain("está activada");
    expect(translate("en-US", "routing.confirmApply")).toBe("Save configuration");
    expect(translate("en-US", "routing.saved")).toContain("when the matching options are on");
    expect(translate("en-US", "routing.saved")).not.toContain("not active");
    expect(translate("pt-BR", "routing.effective")).toBe("Política configurada");
    expect(translate("en-US", "routing.effective")).toBe("Configured policy");
    expect(translate("es-ES", "routing.effective")).toBe("Política configurada");
  });

  it("fills placeholders in one pass, literally", () => {
    expect(fill('Delete "{path}"?', { path: "a$&{count}.txt" })).toBe(
      'Delete "a$&{count}.txt"?',
    );
    expect(fill("{name}@{version}", { name: "app", version: "1.0.0" })).toBe(
      "app@1.0.0",
    );
    expect(fill("{name} {missing}", { name: "app" })).toBe("app {missing}");
    expect(fill("{count} files", { count: 3 })).toBe("3 files");
  });

  it("picks the singular form only for the one category in each locale", () => {
    expect(translatePlural("en-US", 1, "deploy.files.one", "deploy.files.other")).toBe("1 file");
    expect(translatePlural("en-US", 2, "deploy.files.one", "deploy.files.other")).toBe("2 files");
    expect(translatePlural("pt-BR", 1, "deploy.files.one", "deploy.files.other")).toBe("1 arquivo");
    expect(translatePlural("pt-BR", 3, "deploy.files.one", "deploy.files.other")).toBe("3 arquivos");
    expect(translatePlural("es-ES", 1, "workers.badge.disabled.one", "workers.badge.disabled.other")).toBe("1 versión deshabilitada");
    expect(translatePlural("en-US", 1, "workers.badge.errors.one", "workers.badge.errors.other")).toBe("1 recorded error");
    expect(translatePlural("en-US", 0, "workers.badge.errors.one", "workers.badge.errors.other")).toBe("0 recorded errors");
  });
});

describe("numbers inside a plural", () => {
  it("follow the locale", () => {
    const versions = (locale: "en-US" | "es-ES" | "pt-BR", count: number) =>
      translatePlural(locale, count, "workers.versions.one", "workers.versions.other");
    expect(versions("pt-BR", 12345)).toBe("12.345 versões");
    expect(versions("es-ES", 12345)).toBe("12.345 versiones");
    expect(versions("en-US", 12345)).toBe("12,345 versions");
    expect(versions("pt-BR", 1)).toBe("1 versão");
  });
});
