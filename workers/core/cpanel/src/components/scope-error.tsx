import { fill, useI18n } from "../lib/i18n";
import type { ScopeKind, ScopeProblem } from "../lib/scope";

export function ScopeError({
  id,
  kind,
  problem,
}: {
  id: string;
  kind: ScopeKind;
  problem: ScopeProblem | null;
}) {
  const { t } = useI18n();
  if (!problem) return null;
  const text =
    problem.problem === "uncovered"
      ? t(kind === "namespaces" ? "users.invalidNamespaces" : "users.invalidWorkers")
      : t(`scope.${kind}.${problem.problem}`);
  return (
    <p className="text-sm break-words text-destructive" id={id} role="alert">
      {problem.problem === "invalid" ? fill(text, { entry: problem.entry }) : text}
    </p>
  );
}
