import { describe, expect, it } from "vitest";

import { PERMISSION_CATALOG } from "./api";
import {
  missingPermission,
  PERMISSION_GROUPS,
  permissionEntry,
  permissionLabel,
  permissionPhrase,
} from "./permissions";
import { messages, translate, type Locale, type TranslationKey } from "./i18n";

const LOCALES: Locale[] = ["en-US", "es-ES", "pt-BR"];

const codes = PERMISSION_GROUPS.flatMap((group) =>
  group.items.map((item) => item.code),
);

describe("the permission list", () => {
  it("gives every code of the catalog a group and a text", () => {
    // PERMISSION_CATALOG is the source of the codes: each one must appear
    // once, and a text may not exist for a code the catalog does not know.
    expect([...codes].sort()).toEqual([...PERMISSION_CATALOG].sort());
    expect(new Set(codes).size).toBe(codes.length);
  });

  it("names every group in the three languages", () => {
    for (const group of PERMISSION_GROUPS) {
      expect(group.id).toBeTruthy();
      for (const locale of LOCALES) expect(group.name[locale]).toBeTruthy();
    }
  });

  it("writes every short and full text in the three languages", () => {
    for (const group of PERMISSION_GROUPS) {
      for (const item of group.items) {
        for (const locale of LOCALES) {
          expect(item.short[locale], `${item.code} short ${locale}`).toBeTruthy();
          expect(item.full[locale], `${item.code} full ${locale}`).toBeTruthy();
        }
      }
    }
  });

  it("says of what the full text speaks: it is never the short one alone", () => {
    // Outside the forms the name must say what it acts on, so the full text
    // always carries more than the short one.
    for (const group of PERMISSION_GROUPS)
      for (const item of group.items)
        for (const locale of LOCALES)
          expect(item.full[locale], `${item.code} ${locale}`).not.toBe(
            item.short[locale],
          );
  });

  it("has no text that another permission also uses in the same language", () => {
    // The boxes are chosen by their text: two boxes of one language saying
    // the same thing would be one choice the person cannot make.
    for (const locale of LOCALES) {
      const shorts = PERMISSION_GROUPS.flatMap((group) =>
        group.items.map((item) => item.short[locale]),
      );
      expect(new Set(shorts).size).toBe(shorts.length);
    }
  });
});

describe("naming a permission to a person", () => {
  it("labels a known code with the full text, in each language", () => {
    expect(permissionLabel("pt-BR", "workers:read")).toBe("Ver aplicações");
    expect(permissionLabel("en-US", "observability:read")).toBe(
      "View metrics and logs",
    );
    expect(permissionLabel("es-ES", "secrets:write")).toBe("Cambiar secretos");
  });

  it("says the star is everything", () => {
    expect(permissionLabel("pt-BR", "*")).toBe("Tudo");
    expect(permissionLabel("en-US", "*")).toBe("All");
    expect(permissionLabel("es-ES", "*")).toBe("Todo");
  });

  it("shows a code the console does not know as it came", () => {
    expect(permissionLabel("en-US", "future:read")).toBe("future:read");
    expect(permissionPhrase("en-US", "future:read")).toBe("future:read");
  });

  it("speaks a message with the full text and the code after it", () => {
    expect(permissionPhrase("pt-BR", "observability:read")).toBe(
      '"Ver métricas e logs" (observability:read)',
    );
    const t = (key: TranslationKey) => translate("pt-BR", key);
    expect(missingPermission("pt-BR", t, "observability:read")).toBe(
      'Esta conta não tem a permissão "Ver métricas e logs" (observability:read). Um administrador pode concedê-la.',
    );
  });

  it("keeps the sentence of a missing permission for a code it does not know", () => {
    const t = (key: TranslationKey) => translate("en-US", key);
    expect(missingPermission("en-US", t, "future:read")).toBe(
      "This account does not have the future:read permission. An administrator can grant it.",
    );
  });

  it("has the entry of a known code and none of an unknown one", () => {
    expect(permissionEntry("keys:manage")?.code).toBe("keys:manage");
    expect(permissionEntry("future:read")).toBeUndefined();
  });
});

describe("the texts the messages use", () => {
  it("keep the placeholders the call sites fill", () => {
    for (const locale of LOCALES) {
      expect(messages[locale]["data.tab.reason"]).toContain("{first}");
      expect(messages[locale]["data.tab.reason"]).toContain("{second}");
      expect(messages[locale]["data.cardNeedsFiles"]).toContain("{permission}");
      expect(messages[locale]["data.cardNeedsSecrets"]).toContain("{permission}");
    }
  });
});
