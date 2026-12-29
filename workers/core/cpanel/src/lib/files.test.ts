import { describe, expect, it } from "vitest";

import {
  deleteDialogText,
  deleteEntriesCacheUpdates,
  deletablePaths,
  type FileEntry,
} from "./files";
import { translate, type Locale } from "./i18n";

const tFor = (locale: Locale) => (key: Parameters<typeof translate>[1]) =>
  translate(locale, key);

const entries: FileEntry[] = [
  { kind: "dir", name: "src", size: 0 },
  { kind: "file", name: ".edger-revision", size: 4 },
  { kind: "file", name: "index.ts", size: 12 },
];

describe("deleteDialogText", () => {
  it.each([
    ["en-US", 'Delete "a.txt"? This cannot be undone.', "Delete file"],
    ["pt-BR", 'Excluir "a.txt"? Isso não pode ser desfeito.', "Excluir arquivo"],
    ["es-ES", '¿Eliminar "a.txt"? Esto no se puede deshacer.', "Eliminar archivo"],
  ] as const)("asks for a single file in %s", (locale, description, title) => {
    expect(deleteDialogText([{ isDir: false, path: "a.txt" }], tFor(locale), locale)).toEqual({
      description,
      title,
    });
  });

  it.each([
    ["en-US", 'Delete "dir/sub" and everything inside it? This cannot be undone.', "Delete folder"],
    ["pt-BR", 'Excluir "dir/sub" e tudo o que há dentro? Isso não pode ser desfeito.', "Excluir pasta"],
    ["es-ES", '¿Eliminar "dir/sub" y todo lo que contiene? Esto no se puede deshacer.', "Eliminar carpeta"],
  ] as const)("asks for a single folder in %s", (locale, description, title) => {
    expect(deleteDialogText([{ isDir: true, path: "dir/sub" }], tFor(locale), locale)).toEqual({
      description,
      title,
    });
  });

  it.each([
    ["en-US", "Delete 3 selected items? Folders are deleted with everything inside them. This cannot be undone.", "Delete 3 items"],
    ["pt-BR", "Excluir 3 itens selecionados? Pastas são excluídas com tudo o que contêm. Isso não pode ser desfeito.", "Excluir 3 itens"],
    ["es-ES", "¿Eliminar 3 elementos seleccionados? Las carpetas se eliminan con todo lo que contienen. Esto no se puede deshacer.", "Eliminar 3 elementos"],
  ] as const)("asks for a batch in %s", (locale, description, title) => {
    expect(
      deleteDialogText(
        [
          { isDir: false, path: "a.txt" },
          { isDir: true, path: "src" },
          { isDir: false, path: "z.bin" },
        ],
        tFor(locale),
        locale,
      ),
    ).toEqual({ description, title });
  });

  it("keeps a file name with $& and a placeholder literally", () => {
    expect(
      deleteDialogText(
        [{ isDir: false, path: "a$&{count}.txt" }],
        tFor("en-US"),
        "en-US",
      ),
    ).toEqual({
      description: 'Delete "a$&{count}.txt"? This cannot be undone.',
      title: "Delete file",
    });
  });
});

describe("deletablePaths", () => {
  it("keeps the checked entries in listing order", () => {
    expect(deletablePaths(entries, ["index.ts", "src"])).toEqual([
      "src",
      "index.ts",
    ]);
  });

  it("drops .edger-revision even when it is checked", () => {
    expect(deletablePaths(entries, [".edger-revision", "index.ts"])).toEqual([
      "index.ts",
    ]);
  });

  it("ignores selections that are not part of the listing", () => {
    expect(deletablePaths(entries, ["src", "other.txt"])).toEqual(["src"]);
  });
});

describe("deleteEntriesCacheUpdates", () => {
  it("writes the response listing only to the root query when the root is open", () => {
    expect(deleteEntriesCacheUpdates("")).toEqual([
      { action: "set", path: "" },
    ]);
  });

  it("writes the response listing to the root query and refetches the open folder", () => {
    expect(deleteEntriesCacheUpdates("src")).toEqual([
      { action: "set", path: "" },
      { action: "invalidate", path: "src" },
    ]);
  });

  it("never writes the response listing into a subdirectory cache", () => {
    expect(
      deleteEntriesCacheUpdates("src/nested").filter(
        (update) => update.action === "set" && update.path !== "",
      ),
    ).toEqual([]);
  });
});
