import { describe, expect, it } from "vitest";

import { lintDocument } from "../editor-tools.js";
import {
  createProject,
  importProject,
  parseManifest,
  renameInManifest,
  slugify,
  validateFilePath,
  validateProject,
} from "./projects";

describe("project model", () => {
  it("creates a deployable project from a supported template", () => {
    const project = createProject("FetchHandler", "Hello EdgeR");

    expect(project.name).toBe("hello-edger");
    expect(validateProject(project)).toMatchObject({
      entrypoint: "index.ts",
      name: "hello-edger",
      version: "1.0.0",
    });
  });

  it("parses quoted manifest values", () => {
    expect(
      parseManifest('name: app\nversion: "2.1.0"\nentrypoint: index.ts\n'),
    ).toEqual({
      entrypoint: "index.ts",
      kind: undefined,
      name: "app",
      version: "2.1.0",
    });
  });

  it("normalizes names and rejects traversal paths", () => {
    expect(slugify("  Minha Aplicação  ")).toBe("minha-aplica-o");
    expect(() => validateFilePath("../secret.txt")).toThrow(
      "Invalid project file path",
    );
  });

  const withVersion = (line: string) => ({
    files: { "index.ts": "", "manifest.yaml": `name: app\n${line}\nentrypoint: index.ts\n` },
  });

  const problems = (line: string) => {
    const { files } = withVersion(line);
    return lintDocument("manifest.yaml", files["manifest.yaml"], files);
  };

  // The rule of the `semver` crate, which the install uses.
  it.each([
    "1.0.0",
    "0.0.0",
    "10.20.30",
    "1.0.0-rc.1",
    "1.0.0-0a",
    "1.0.0--",
    "1.0.0-alpha-1.0.x",
    "1.0.0+build.007",
    "1.0.0-rc.1+5",
    "18446744073709551615.0.0",
    "latest",
  ])("accepts the version %s", (version) => {
    expect(validateProject(withVersion(`version: ${version}`)).version).toBe(version);
    expect(validateProject(withVersion(`version: "${version}"`)).version).toBe(version);
    expect(problems(`version: "${version}"`)).toEqual([]);
  });

  it.each([
    "1",
    "1.0",
    "1.0.0.0",
    "01.0.0",
    "1.00.0",
    "1.0.01",
    "v1.0.0",
    "1.0.x",
    "1.0.0-",
    "1.0.0-01",
    "1.0.0-rc..1",
    "1.0.0-rc_1",
    "1.0.0+",
    "1.0.0 beta",
    "-1.0.0",
    "18446744073709551616.0.0",
    "Latest",
    "newest",
  ])("refuses the version %s with an example that works", (version) => {
    let message = "";
    try {
      validateProject(withVersion(`version: "${version}"`));
    } catch (reason) {
      message = (reason as Error).message;
    }
    expect(message).toContain(`"${version}" is not accepted`);
    const examples = message.match(/\d+\.\d+\.\d+(?:-[a-z.0-9]*\d)?/g)!.slice(-2);
    expect(examples).toEqual(["1.0.0", "1.0.0-rc.1"]);
    // Problems says the same as the deploy, at the line of the version.
    expect(problems(`version: "${version}"`)).toEqual([{ column: 9, line: 2, message, severity: "error" }]);
    expect(problems(`# note\nversion:\n  "${version}"`)).toEqual([{ column: 8, line: 3, message, severity: "error" }]);
  });

  it.each([
    "version:\n  1.2.3",
    "version:\r\n  1.2.3\r",
    'version:\n  "1.2.3" # quoted',
    "version: # comment\n\n# another\n   1.2.3 # and another",
    "version:\n\t1.2.3",
  ])("reads a value on the next line, indented: %j", (line) => {
    expect(validateProject(withVersion(line)).version).toBe("1.2.3");
    const name = line.replace("version", "name").replace("1.2.3", "my-app");
    expect(
      parseManifest(`version: 1.0.0\n${name}\nentrypoint: index.ts\n`),
    ).toMatchObject({ entrypoint: "index.ts", name: "my-app", version: "1.0.0" });
  });

  it.each([
    "version:\nkind: fetch",
    "version:\n  kind: fetch",
    "version:\n  kind:",
    "version:\n1.2.3",
    'version: ""',
    "version: ''\n  1.2.3",
  ])("never takes the next key, or a line without indent, as a value: %j", (line) => {
    expect(parseManifest(`name: app\n${line}\nentrypoint: index.ts\n`).version).toBeUndefined();
    expect(() => validateProject(withVersion(line))).toThrow(
      "Manifest name and version are required",
    );
  });

  it("reads a value without its comment, and never the next line", () => {
    expect(validateProject(withVersion("version: 1.2.3 # next")).version).toBe("1.2.3");
    expect(validateProject(withVersion('version: "1.2.3" # next')).version).toBe("1.2.3");
    for (const line of ["version:", "version: # later"])
      expect(() => validateProject(withVersion(line))).toThrow(
        "Manifest name and version are required",
      );
  });

  it.each([
    ["version: 1.2.3 # next", []],
    ["version:\n  1.2.3", []],
    ["version:", ["Manifest version is required."]],
    ["version:\nkind: fetch", ["Manifest version is required."]],
  ])("Problems reads the manifest in the same way: %j", (line, messages) => {
    const { files } = withVersion(line);
    const found = lintDocument("manifest.yaml", files["manifest.yaml"], files);
    expect(found.map(({ message }: { message: string }) => message)).toEqual(messages);
  });

  it.each([
    ["name: app\nversion: 1.0.0\n", "name: new\nversion: 1.0.0\n"],
    ["name: app\r\nversion: 1.0.0\r\n", "name: new\r\nversion: 1.0.0\r\n"],
    ["version: 1.0.0\nname: app", "version: 1.0.0\nname: new"],
    ["name:\n  app\nversion: 1.0.0\n", "name: new\nversion: 1.0.0\n"],
    ["name: >-\n  app\nversion: 1.0.0\n", "name: new\nversion: 1.0.0\n"],
    ["name: app\n  # keep\n\nversion: 1.0.0\n", "name: new\n  # keep\n\nversion: 1.0.0\n"],
    ["name:\n# keep\n  app\nversion: 1.0.0\n", "name: new\n# keep\nversion: 1.0.0\n"],
    ["name: app\nenv:\n  name: other\n", "name: new\nenv:\n  name: other\n"],
    ["kind: fetch\n", "kind: fetch\n"],
  ])("a rename changes only the name: %j", (before, after) => {
    expect(renameInManifest(before, "new")).toBe(after);
  });

  it("still imports a folder whose version has to be fixed", async () => {
    const { files } = withVersion("version: 1.0");
    const folder = Object.entries(files).map(([path, text]) => ({
      name: path,
      text: async () => text,
      webkitRelativePath: `app/${path}`,
    }));
    const project = await importProject(folder as unknown as FileList);
    expect(project.version).toBe("1.0");
    expect(() => validateProject(project)).toThrow('"1.0" is not accepted');
  });
});
