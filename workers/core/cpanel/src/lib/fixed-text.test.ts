import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import ts from "typescript";

// The Observability, Logs and Files screens of main.tsx, and the shared
// components of the applications list and of the app screens (EDG-221), must
// say everything through useI18n.
// This guard parses main.tsx, and the files named below, and fails on fixed
// screen text, so a new hard-coded string cannot slip in without a key in
// all three locales. It does not see a text given to a function, nor one in a
// variable that starts in lower case: those look like a key or a class.
const SCOPED = new Set(["Observability", "Logs", "Files"]);

const SHARED = [
  "app-data",
  "app-deployments",
  "app-frame",
  "app-list",
  "column-visibility",
  "confirm-dialog",
  "data-table",
  "publish-dialog",
  "live-state",
  "metric-card",
  "value-dialog",
  "version-actions",
  "worker-env",
  "worker-secrets",
];

// `confirmLabel`, `searchPlaceholder`, `rowsPerPage` and `pageSummary` too.
const readable = (name: string) =>
  /^(alt|aria-describedby|header)$|(description|label|page|placeholder|summary|text|title)$/i.test(name);

// Fixed values that are not screen text. Each entry needs its reason.
const EXCEPTIONS: Record<string, string> = {
  "@": "separator between a worker name and its version, not screen text",
  "-problem": "suffix of a DOM id, never shown",
  "—": "empty placeholder, carries no letters",
  info: "fallback level value used as a key into the level labels, not screen text",
  runtime: "technical fallback for an event with no worker; server data, shown as-is",
};

function hasLetters(text: string): boolean {
  return /[A-Za-zÀ-ÿ]/.test(text);
}

function position(sourceFile: ts.SourceFile, node: ts.Node): string {
  const { line, character } = sourceFile.getLineAndCharacterOfPosition(
    node.getStart(sourceFile),
  );
  return `${sourceFile.fileName}:${line + 1}:${character + 1}`;
}

// Literal texts an expression can hide: a direct string or template, the
// branches of a conditional, both sides of ?? / || / &&, and the parts of
// a template with substitutions. Comparisons, calls (t, plural, ...) and
// every other shape yield nothing, so technical values are not flagged.
function expressionLiterals(node: ts.Node): string[] {
  if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node))
    return [node.text];
  if (ts.isTemplateExpression(node)) {
    const parts = [node.head.text, ...node.templateSpans.map((span) => span.literal.text)];
    return parts.filter((part) => part !== "");
  }
  if (ts.isConditionalExpression(node))
    return [...expressionLiterals(node.whenTrue), ...expressionLiterals(node.whenFalse)];
  if (
    ts.isBinaryExpression(node) &&
    [
      ts.SyntaxKind.QuestionQuestionToken,
      ts.SyntaxKind.BarBarToken,
      ts.SyntaxKind.AmpersandAmpersandToken,
    ].includes(node.operatorToken.kind)
  )
    return [...expressionLiterals(node.left), ...expressionLiterals(node.right)];
  if (ts.isParenthesizedExpression(node)) return expressionLiterals(node.expression);
  return [];
}

function flaggedLiterals(node: ts.Node): string[] {
  return expressionLiterals(node).filter(
    (text) => hasLetters(text) && !(text in EXCEPTIONS),
  );
}

export function analyzeFixedText(
  text: string,
  names: ReadonlySet<string> | "all" = SCOPED,
  file = "main.tsx",
): string[] {
  const sourceFile = ts.createSourceFile(
    file,
    text,
    ts.ScriptTarget.Latest,
    true,
    ts.ScriptKind.TSX,
  );
  const violations: string[] = [];
  const visit = (node: ts.Node, parent: ts.Node | undefined) => {
    if (ts.isJsxText(node)) {
      const trimmed = node.text.trim();
      if (trimmed && hasLetters(trimmed) && !(trimmed in EXCEPTIONS))
        violations.push(
          `${position(sourceFile, node)}: fixed JsxText ${JSON.stringify(trimmed)}`,
        );
    } else if (
      ts.isJsxExpression(node) &&
      parent !== undefined &&
      (ts.isJsxElement(parent) || ts.isJsxFragment(parent)) &&
      node.expression
    ) {
      for (const literal of flaggedLiterals(node.expression))
        violations.push(
          `${position(sourceFile, node)}: fixed JSX child literal ${JSON.stringify(literal)}`,
        );
    } else if (ts.isJsxAttribute(node)) {
      const name = ts.isJsxNamespacedName(node.name) ? undefined : node.name.text;
      if (name !== undefined && readable(name) && node.initializer) {
        const literals = ts.isStringLiteral(node.initializer)
          ? [node.initializer.text]
          : ts.isJsxExpression(node.initializer) && node.initializer.expression
            ? flaggedLiterals(node.initializer.expression)
            : [];
        for (const literal of literals.filter(
          (text) => hasLetters(text) && !(text in EXCEPTIONS),
        ))
          violations.push(
            `${position(sourceFile, node)}: fixed ${name} literal ${JSON.stringify(literal)}`,
          );
      }
    } else if (ts.isVariableDeclaration(node) && node.initializer) {
      // A text kept in a variable reaches the screen too. Only what reads as a
      // sentence or a label counts: a class, a route or a key does not.
      for (const literal of flaggedLiterals(node.initializer))
        if (/^\s*[A-ZÀ-Þ][a-zß-ÿ]/.test(literal))
          violations.push(
            `${position(sourceFile, node)}: fixed variable literal ${JSON.stringify(literal)}`,
          );
    } else if (ts.isNewExpression(node)) {
      for (const argument of node.arguments ?? []) {
        for (const literal of flaggedLiterals(argument))
          violations.push(
            `${position(sourceFile, node)}: fixed new ${node.expression.getText(sourceFile)} literal ${JSON.stringify(literal)}`,
          );
      }
    } else if (ts.isObjectLiteralExpression(node)) {
      for (const property of node.properties) {
        if (!ts.isPropertyAssignment(property)) continue;
        const key = ts.isStringLiteral(property.name) || ts.isIdentifier(property.name)
          ? property.name.text
          : undefined;
        if (key !== undefined && readable(key)) {
          for (const literal of flaggedLiterals(property.initializer))
            violations.push(
              `${position(sourceFile, property)}: fixed ${key} literal ${JSON.stringify(literal)}`,
            );
        }
      }
    }
    ts.forEachChild(node, (child) => visit(child, node));
  };
  if (names === "all") {
    visit(sourceFile, undefined);
    return violations;
  }
  const seen = new Set<string>();
  for (const statement of sourceFile.statements) {
    if (
      ts.isFunctionDeclaration(statement) &&
      statement.name !== undefined &&
      names.has(statement.name.text)
    ) {
      seen.add(statement.name.text);
      visit(statement, undefined);
    }
  }
  // A screen that moved to another file would pass without being read.
  for (const name of names)
    if (!seen.has(name)) violations.push(`${name}: not found, point the guard at it`);
  return violations;
}

describe("fixed screen text in main.tsx", () => {
  it("keeps the scoped screens free of fixed text", () => {
    const text = readFileSync(new URL("../main.tsx", import.meta.url), "utf8");
    const violations = analyzeFixedText(text);
    expect(violations).toEqual([]);
  });
});

describe("fixed screen text in the shared components", () => {
  it.each(SHARED)("keeps %s free of fixed text", (name) => {
    const file = `components/${name}.tsx`;
    const text = readFileSync(new URL(`../${file}`, import.meta.url), "utf8");
    expect(analyzeFixedText(text, "all", file)).toEqual([]);
  });
});

describe("fixed-text analyzer", () => {
  const names = new Set(["Logs"]);
  const snippet = (body: string) =>
    body.startsWith("const") || body.startsWith("throw")
      ? `function Logs() {\n  ${body}\n  return null;\n}`
      : `function Logs() {\n  return (\n    <div>\n${body}\n    </div>\n  );\n}`;

  it.each([
    ['<span>{cond ? "Yes" : "No"}</span>', "conditional"],
    ['<span>{name ?? "Fallback"}</span>', "nullish fallback"],
    ['<span>{name || "Fallback"}</span>', "logical-or fallback"],
    ['<span>{flag && "Shown"}</span>', "logical-and"],
    ['<span>{`Hello ${name}`}</span>', "template in a JSX child"],
    ['<span aria-label={`Time ${x}`}>x</span>', "template in a readable prop"],
    ['<span title="Fixed title">x</span>', "fixed title prop"],
    ['const columns = [{ header: "Time" }];', "object property"],
    ['<ConfirmDialog confirmLabel="Delete" />', "label of a dialog"],
    ['<Combobox searchPlaceholder="Search workers" />', "placeholder of a search"],
    ['const grid = { pageSummary: `Page ${page} of ${pages}` };', "summary of a table"],
    ['const grid = { rowsPerPage: "Rows per page" };', "label of the pages"],
    ['throw new Error("Something broke");', "new Error"],
    ['const label = empty ? "No events" : name;', "text in a variable"],
  ])("flags %s", (body, label) => {
    const violations = analyzeFixedText(snippet(body), names);
    expect(violations.length, label).toBeGreaterThan(0);
  });

  it("reads every component of a shared file", () => {
    const text = 'const Pages = () => <span>Rows per page</span>;';
    expect(analyzeFixedText(text, "all", "shared.tsx")).toEqual([
      'shared.tsx:1:27: fixed JsxText "Rows per page"',
    ]);
  });

  it("flags a screen that is not in the file any more", () => {
    expect(analyzeFixedText("function Other() {}", names)).toEqual([
      "Logs: not found, point the guard at it",
    ]);
  });

  it.each([
    ['<span>{kind === "all" ? t("grid.pageSummary") : kind}</span>', "comparison and t() call"],
    ['<span>{plural(2, "a.one", "a.other")}</span>', "plural() call"],
    ['const label = `worker@${name}`;', "template outside JSX"],
    ['const tone = wide ? "flex items-center" : "text-sm";', "class in a variable"],
    ['<span>{level ?? "info"}</span>', "technical fallback"],
    ['<span>{t("logs.table.time")}</span>', "translated text"],
  ])("does not flag %s", (body, label) => {
    expect(analyzeFixedText(snippet(body), names), label).toEqual([]);
  });
});
