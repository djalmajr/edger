import { useMutation } from "@tanstack/react-query";
import { Button } from "@edger/ui/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@edger/ui/components/ui/dialog";
import { Input } from "@edger/ui/components/ui/input";
import {
  CircleCheckIcon,
  FileArchiveIcon,
  UploadCloudIcon,
  UploadIcon,
} from "@edger/ui/icons/lucide";
import * as React from "react";

import {
  type AppAddress,
  apiJson,
  ApiError,
  canChangeApp,
  CORE_APP_NAMES,
  type Principal,
  workerUrl,
} from "../lib/api";
import { formatBytes } from "../lib/format";
import { fill, type TranslationKey, useI18n } from "../lib/i18n";
import {
  EnvFileResult,
  type InstalledWorker,
  RetiredVersions,
} from "./deploy-result";
import { ActionError } from "./live-state";
import { ValueDialog } from "./value-dialog";

// The publish dialog (EDG-221): the package, the note, the inspection and
// the answer. The list of applications and the page of an app mount it. The
// verb everywhere is Publish: the package goes live as soon as it passes the
// check, and the version that answered keeps serving until then.

export interface InspectedPackage {
  adapter: string | null;
  /** Where a visit would reach the version; `null` when none does. */
  address?: AppAddress | null;
  base: string | null;
  currentDefault: string | null;
  /** The D1 migrations the server found (EDG-221); absent when none. */
  databaseChanges?: { database: string; files: string[] }[];
  entrypoint: string | null;
  expandedBytes: number;
  files: number;
  hosts: string[];
  kind: string;
  name: string;
  namespace: string | null;
  version: string;
  visibility: string;
  warnings: { code: string; message: string; names?: string[] }[];
}

const INSPECT_WARNING_KEYS: Record<string, string> = {
  ENV_FILE: "deploy.inspect.env_file",
  MISSING_SECRETS: "deploy.inspect.missing_secrets",
  NAME_FROM_FILE: "deploy.inspect.name_from_file",
  REPLACES_DEFAULT: "deploy.inspect.replaces_default",
  RUNS_RELEASE: "deploy.inspect.runs_release",
  SECRET_VERSION_MISSING: "deploy.inspect.secret_version_missing",
  VERSION_LATEST: "deploy.inspect.version_latest",
};

/** The server rule (EDG-221): one line, at most 200 characters. */
const NOTE_LIMIT = 200;
/** The counter only appears while there is little room left. */
const NOTE_COUNT_FROM = 160;

/** The step answers the console knows; anything else is shown as it came. */
const ANSWERS: Record<string, TranslationKey> = {
  completed: "deploy.result.completed",
  passed: "deploy.result.passed",
};
const DONE = new Set(["completed", "passed"]);

function bytesBody(bytes: Uint8Array): ArrayBuffer {
  return bytes.buffer.slice(
    bytes.byteOffset,
    bytes.byteOffset + bytes.byteLength,
  ) as ArrayBuffer;
}

/** The server counts characters, and a half of one cannot be sent. */
const cutNote = (text: string) =>
  Array.from(text.replace(/\p{Surrogate}/gu, ""))
    .slice(0, NOTE_LIMIT)
    .join("");

/** An address as a person says it: without the scheme and the last slash. */
const shownAddress = (url: string) =>
  url.replace(/^https?:\/\//, "").replace(/\/$/, "");

/** One step of the live answer: a green line for what ran. */
function StepLine({
  done,
  label,
  sub,
  value,
}: {
  done: boolean;
  label: string;
  sub?: string;
  value?: string;
}) {
  return (
    <div className="border-b pb-2 last:border-b-0" data-step={label}>
      <div className="flex items-center justify-between gap-3">
        <span className="flex items-center gap-1.5">
          {done && (
            <CircleCheckIcon aria-hidden className="size-4 text-emerald-700" />
          )}
          <span>{label}</span>
        </span>
        {value && <span className="text-muted-foreground">{value}</span>}
      </div>
      {sub && (
        <p className="mt-1 pl-6 text-xs text-muted-foreground">{sub}</p>
      )}
    </div>
  );
}

export function PublishDialog({
  answering = false,
  apiKey,
  app,
  appsUrl,
  onClosed,
  onDeployed,
  onOpenChange,
  open,
  principal,
}: {
  /** The app of the page has a version that answers, to go back to. */
  answering?: boolean;
  apiKey: string;
  /** The app whose page opened the dialog: only its package is accepted. */
  app?: string;
  appsUrl?: string | null;
  /** Called when the dialog closes after an answer: the app to show. */
  onClosed(name: string | undefined): void;
  onDeployed(): Promise<void>;
  onOpenChange(open: boolean): void;
  open: boolean;
  principal: Principal;
}) {
  const [stage, setStage] = React.useState<{
    error?: Error;
    file?: File;
    inspecting?: boolean;
    inspection?: InspectedPackage;
    noteError?: string;
    zip?: Uint8Array;
  }>({});
  const [note, setNote] = React.useState("");
  const [installed, setInstalled] = React.useState<{
    answer: InstalledWorker;
    files: number;
    previous: string | null;
  }>();
  const [failure, setFailure] = React.useState<Error>();
  const [secretToAdd, setSecretToAdd] = React.useState<string>();
  const [dragging, setDragging] = React.useState(false);
  const { locale, plural, t } = useI18n();
  // Links the refusal of the note to the field without a fixed id.
  const noteErrorId = React.useId();
  const input = React.useRef<HTMLInputElement>(null);
  const generation = React.useRef(0);
  const inspectController = React.useRef<AbortController | null>(null);
  React.useEffect(
    () => () => {
      generation.current += 1;
      inspectController.current?.abort();
    },
    [],
  );
  async function stageFile(file: File) {
    // What goes in is what was checked: nothing changes it on the way.
    if (publish.isPending) return;
    const current = ++generation.current;
    inspectController.current?.abort();
    const controller = new AbortController();
    inspectController.current = controller;
    if (file.size > 64 * 1024 * 1024) {
      setStage({
        error: new Error(t("deploy.error.tooLarge")),
        file,
      });
      return;
    }
    // Nothing to publish while the new file is read: the accepted one is gone.
    setStage({ file, inspecting: true });
    let zip: Uint8Array;
    try {
      zip = new Uint8Array(await file.arrayBuffer());
    } catch {
      if (generation.current !== current) return;
      setStage({ error: new Error(t("deploy.error.unreadable")), file });
      return;
    }
    if (generation.current !== current) return;
    setStage({ file, inspecting: true, zip });
    try {
      const inspection = await apiJson<InspectedPackage>(
        apiKey,
        "/api/admin/workers/inspect",
        {
          body: bytesBody(zip),
          headers: {
            "content-type": "application/zip",
            "x-edger-package-name": file.name,
          },
          method: "POST",
          signal: controller.signal,
        },
      );
      if (generation.current !== current) return;
      setStage({ file, inspection, zip });
    } catch (reason) {
      if (generation.current !== current || controller.signal.aborted) return;
      setStage({
        error: reason instanceof Error ? reason : new Error(String(reason)),
        file,
        zip,
      });
    }
  }
  const publish = useMutation({
    mutationFn: () => {
      // An empty note is not sent: the history line then says nothing.
      const trimmed = note.trim();
      const query =
        trimmed === "" ? "" : `?note=${encodeURIComponent(trimmed)}`;
      return apiJson<InstalledWorker>(
        apiKey,
        `/api/admin/workers/install${query}`,
        {
          body: stage.zip ? bytesBody(stage.zip) : undefined,
          headers: {
            "content-type": "application/zip",
            "x-edger-package-name": stage.file?.name ?? `${app ?? "app"}.zip`,
          },
          method: "POST",
        },
      );
    },
    onSuccess: (answer) => {
      // The answer does not wait for the list, which is read again behind it.
      setInstalled({
        answer,
        files: stage.inspection?.files ?? 0,
        previous: stage.inspection?.currentDefault ?? null,
      });
      void onDeployed();
    },
    onMutate: () => setStage((current) => ({ ...current, noteError: undefined })),
    onError: (error) => {
      // The server's refusal of the note says so at the field, and the
      // package stays chosen: the fix is one line or a shorter text.
      if (
        error instanceof ApiError &&
        error.status === 400 &&
        error.message.startsWith("note must ")
      ) {
        setStage((current) => ({ ...current, noteError: error.message }));
        return;
      }
      setFailure(error);
      // Without an answer, the version may be there: the list is read again.
      if (!(error instanceof ApiError)) void onDeployed();
    },
  });
  function close(afterAnswer: boolean) {
    if (publish.isPending) return;
    inspectController.current?.abort();
    generation.current += 1;
    const name = installed?.answer.name ?? stage.inspection?.name ?? app;
    setStage({});
    setNote("");
    setInstalled(undefined);
    setFailure(undefined);
    setSecretToAdd(undefined);
    onOpenChange(false);
    if (afterAnswer) onClosed(name);
  }
  // A field of one line joins the pasted lines without a space between them.
  function pasteNote(event: React.ClipboardEvent<HTMLInputElement>) {
    const pasted = event.clipboardData.getData("text");
    if (!/[\r\n]/.test(pasted)) return;
    event.preventDefault();
    const { selectionEnd, selectionStart, value } = event.currentTarget;
    const before = value.slice(0, selectionStart ?? value.length);
    const after = value.slice(selectionEnd ?? value.length);
    setNote(
      cutNote(
        `${before}${pasted.replace(/\s*[\r\n]+\s*/g, " ")}${after}`,
      ),
    );
  }
  function pickDropped(file: File | undefined) {
    if (!file || publish.isPending) return;
    if (!file.name.toLowerCase().endsWith(".zip")) {
      generation.current += 1;
      inspectController.current?.abort();
      setStage({ error: new Error(t("deploy.error.onlyZip")), file });
      return;
    }
    void stageFile(file);
  }
  // The whole dialog takes the file, before and after another one.
  const dropHandlers = {
    onDragOver: (event: React.DragEvent) => {
      event.preventDefault();
      event.dataTransfer.dropEffect = "copy";
      setDragging(true);
    },
    onDragLeave: () => setDragging(false),
    onDrop: (event: React.DragEvent) => {
      event.preventDefault();
      setDragging(false);
      pickDropped(event.dataTransfer.files[0]);
    },
  };
  const inspection = stage.inspection;
  const noteLength = Array.from(note).length;
  // The version gets the visits: what the server says, never a guess.
  const goesLive = inspection?.warnings.some(
    (warning) => warning.code === "REPLACES_DEFAULT",
  );
  const foreign = inspection !== undefined && app !== undefined && inspection.name !== app;
  // The D1 migrations of the package (EDG-221): only entries that name files
  // count; without files there is nothing to say.
  const dbChanges = (inspection?.databaseChanges ?? []).filter(
    (entry) => entry.files.length > 0,
  );
  const dbChangeFiles = dbChanges.reduce((sum, entry) => sum + entry.files.length, 0);
  const canAddSecrets =
    inspection !== undefined &&
    !foreign &&
    canChangeApp(principal, "secrets:write", inspection.name);
  const missingSecrets =
    inspection?.warnings.find((warning) => warning.code === "MISSING_SECRETS")
      ?.names ?? [];
  const shownWarnings =
    inspection?.warnings.filter(
      (warning) =>
        warning.code !== "MISSING_SECRETS" && warning.code !== "REPLACES_DEFAULT",
    ) ?? [];

  // Each step has controls of its own. When the one with the focus leaves with
  // its step, the focus goes to the first one of the next, not to the page.
  const popup = React.useRef<HTMLDivElement>(null);
  const step = installed
    ? "installed"
    : failure
      ? "failed"
      : inspection || stage.inspecting
        ? "file"
        : "empty";
  React.useEffect(() => {
    if (!open || secretToAdd !== undefined) return;
    if (document.activeElement !== document.body) return;
    popup.current?.querySelector<HTMLElement>("[data-step-focus]")?.focus();
  }, [open, secretToAdd, stage.inspecting, step]);

  const header = (title: string, description?: string) => (
    <DialogHeader>
      <DialogTitle>{title}</DialogTitle>
      {description !== undefined && description !== "" && (
        <DialogDescription>{description}</DialogDescription>
      )}
    </DialogHeader>
  );

  // The answer of the server, in the three shapes: live, refused with a
  // status, and no answer at all. From all of them the history of the app
  // is the place to look; the dialog only says what it knows.
  if (installed) {
    const answer = installed.answer;
    const url = workerUrl(answer, appsUrl);
    const isDefault = answer.defaultVersion === answer.version;
    const tookDefault = isDefault && installed.previous !== answer.version;
    return (
      <Dialog onOpenChange={(next) => !next && close(true)} open={open}>
        <DialogContent
          className="sm:max-w-lg"
          closeLabel={t("dialog.close")}
          ref={popup}
        >
          {header(
            fill(
              t(isDefault ? "deploy.result.title" : "deploy.result.installedTitle"),
              { version: answer.version },
            ),
          )}
          <div className="grid gap-2 text-sm" role="status">
            <StepLine
              done
              label={t("deploy.result.installed")}
              value={plural(
                installed.files,
                "deploy.files.one",
                "deploy.files.other",
              )}
            />
            {answer.release !== "not_configured" && (
              <StepLine
                done={DONE.has(answer.release)}
                label={t("deploy.result.release")}
                value={ANSWERS[answer.release] ? t(ANSWERS[answer.release]) : answer.release}
              />
            )}
            {answer.health !== "not_configured" && (
              <StepLine
                done={DONE.has(answer.health)}
                label={t("deploy.result.health")}
                value={ANSWERS[answer.health] ? t(ANSWERS[answer.health]) : answer.health}
              />
            )}
            {tookDefault ? (
              <StepLine
                done
                label={t("deploy.traffic.changed")}
                sub={
                  installed.previous &&
                  !answer.retired?.includes(installed.previous)
                    ? fill(t("deploy.traffic.stays"), {
                        previous: installed.previous,
                      })
                    : undefined
                }
              />
            ) : (
              !isDefault &&
              answer.defaultVersion && (
                <p className="text-muted-foreground">
                  {fill(t("deploy.result.notDefault"), {
                    version: answer.defaultVersion,
                  })}
                </p>
              )
            )}
            <EnvFileResult env={answer.env} />
            <RetiredVersions
              retired={answer.retired}
              retireError={answer.retireError}
            />
          </div>
          <DialogFooter>
            <Button
              data-step-focus
              onClick={() => close(true)}
              variant="outline"
            >
              {t("dialog.close")}
            </Button>
            {url && (
              <Button
                onClick={() => window.open(url, "_blank", "noopener,noreferrer")}
              >
                {fill(t("deploy.open"), { address: shownAddress(url) })}
              </Button>
            )}
          </DialogFooter>
        </DialogContent>
      </Dialog>
    );
  }
  if (failure) {
    const answered = failure instanceof ApiError;
    const version = inspection?.version ?? "—";
    return (
      <Dialog onOpenChange={(next) => !next && close(false)} open={open}>
        <DialogContent
          className="sm:max-w-lg"
          closeLabel={t("dialog.close")}
          ref={popup}
        >
          {header(
            fill(
              t(answered ? "deploy.failed.title" : "deploy.noanswer.title"),
              { version },
            ),
            answered
              ? inspection?.currentDefault
                ? t("deploy.failed.keeps")
                : t("deploy.failed.description")
              : t("deploy.failed.noanswer"),
          )}
          {answered && (
            <pre
              className="max-h-40 overflow-auto rounded-lg border bg-muted p-3 font-mono text-xs break-words whitespace-pre-wrap"
              role="alert"
              tabIndex={0}
            >
              {failure.message}
            </pre>
          )}
          <DialogFooter>
            <Button
              data-step-focus
              onClick={() => close(false)}
              variant="outline"
            >
              {t("dialog.close")}
            </Button>
            <Button onClick={() => setFailure(undefined)}>
              {t("deploy.retry")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    );
  }

  // The rule is the server's (EDG-204). An app with hosts of its own answers
  // at each one of them.
  const inspectedUrl =
    inspection &&
    workerUrl(
      {
        address: inspection.address ?? undefined,
        origin: CORE_APP_NAMES.has(inspection.name) ? "core" : "user",
      },
      appsUrl,
    );
  const inspectedAddress =
    inspectedUrl &&
    (inspection.address && "host" in inspection.address
      ? inspection.hosts.join(", ")
      : shownAddress(inspectedUrl));
  const description = !inspection
    ? t(answering ? "deploy.description" : "deploy.description.first")
    : goesLive
      ? t(
          inspection.currentDefault
            ? "deploy.description"
            : "deploy.description.first",
        )
      : inspection.currentDefault
        ? fill(t("deploy.description.kept"), {
            current: inspection.currentDefault,
          })
        : t("deploy.description.hidden");

  return (
    <Dialog onOpenChange={(next) => !next && close(false)} open={open}>
      <DialogContent
        className="sm:max-w-lg"
        closeLabel={t("dialog.close")}
        ref={popup}
        {...dropHandlers}
      >
        {header(t("deploy.title"), description)}
        <div className="grid gap-1.5">
          <span className="text-sm font-medium">{t("deploy.package")}</span>
          {inspection || stage.inspecting ? (
            <div className="flex items-center gap-3 rounded-lg border p-3">
              <FileArchiveIcon aria-hidden className="size-6 shrink-0 text-primary" />
              <span className="grid min-w-0 flex-1">
                <strong className="truncate text-sm">{stage.file?.name}</strong>
                <small className="text-muted-foreground">
                  {formatBytes(stage.file?.size ?? 0, locale)}
                  {inspection &&
                    ` · ${plural(inspection.files, "deploy.files.one", "deploy.files.other")}`}
                </small>
              </span>
              <Button
                data-step-focus
                disabled={publish.isPending}
                onClick={() => input.current?.click()}
                size="sm"
                variant="outline"
              >
                {t("deploy.change")}
              </Button>
            </div>
          ) : (
            <>
              <button
                aria-label={t("deploy.drop")}
                data-step-focus
                className={
                  dragging
                    ? "grid min-h-24 place-items-center rounded-xl border-2 border-dashed border-primary bg-accent/50 p-4 text-center transition-colors"
                    : "grid min-h-24 place-items-center rounded-xl border-2 border-dashed p-4 text-center transition-colors hover:bg-accent/50"
                }
                onClick={() => input.current?.click()}
                type="button"
              >
                <span>
                  <UploadCloudIcon className="mx-auto mb-2 size-8 text-muted-foreground" />
                  <strong className="block text-sm">{t("deploy.drop")}</strong>
                  {stage.file && (
                    <span className="mt-2 block text-sm break-all">
                      {stage.file.name}
                    </span>
                  )}
                </span>
              </button>
              <small className="text-center text-muted-foreground">
                {t("deploy.limit")}
              </small>
            </>
          )}
          <Input
            accept=".zip"
            className="hidden"
            ref={input}
            type="file"
            onChange={(event) => {
              const file = event.currentTarget.files?.[0];
              // The same file, corrected, can be chosen again.
              event.currentTarget.value = "";
              if (file) void stageFile(file);
            }}
          />
        </div>
        <ActionError className="rounded-lg border border-destructive/30 bg-destructive/10 p-3 text-red-700 dark:text-destructive" error={stage.error}>
          {stage.error?.message}
        </ActionError>
        {stage.inspecting && (
          <p role="status" className="text-sm text-muted-foreground">
            {t("deploy.inspecting")}
          </p>
        )}
        {inspection && (
          <>
            {foreign && (
              <p
                className="rounded-lg border border-yellow-600/40 bg-yellow-500/10 p-3 text-sm"
                role="alert"
              >
                {fill(t("deploy.foreign"), { app: app ?? "", name: inspection.name })}
              </p>
            )}
            <dl className="grid gap-2 text-sm">
              <div className="flex justify-between gap-3 border-b pb-2">
                <dt className="text-muted-foreground">
                  {t("deploy.row.version")}
                </dt>
                <dd>
                  {goesLive && inspection.currentDefault
                    ? fill(t("deploy.row.replaces"), {
                        current: inspection.currentDefault,
                        new: inspection.version,
                      })
                    : inspection.version}
                </dd>
              </div>
              <div className="flex justify-between gap-3 border-b pb-2">
                <dt className="text-muted-foreground">
                  {t("deploy.row.address")}
                </dt>
                <dd className="text-right break-all">
                  {inspectedAddress || "—"}
                </dd>
              </div>
            </dl>
            {shownWarnings.map((warning) => (
              <p
                className="rounded-lg border border-yellow-600/40 bg-yellow-500/10 p-3 text-sm break-words"
                key={warning.code}
              >
                {t(
                  (INSPECT_WARNING_KEYS[warning.code] ??
                    "deploy.inspect.unknown") as TranslationKey,
                )}
                {warning.names && warning.names.length > 0
                  ? `: ${warning.names.join(", ")}`
                  : ""}
              </p>
            ))}
            {dbChangeFiles > 0 && (
              <div className="rounded-lg border border-yellow-600/40 bg-yellow-500/10 p-3 text-sm">
                <p>
                  {plural(
                    dbChangeFiles,
                    goesLive
                      ? "deploy.dbChanges.startsOne"
                      : "deploy.dbChanges.liveOne",
                    goesLive
                      ? "deploy.dbChanges.startsOther"
                      : "deploy.dbChanges.liveOther",
                  )}
                </p>
                <details className="pt-1">
                  <summary className="cursor-pointer">
                    {t("deploy.dbChanges.files")}
                  </summary>
                  <ul className="grid gap-1 pt-1">
                    {dbChanges.map((change) => (
                      <li key={change.database}>
                        <span className="font-medium">{change.database}</span>
                        <ul className="grid gap-0.5 pl-4 font-mono text-xs">
                          {change.files.map((file) => (
                            <li key={file}>{file}</li>
                          ))}
                        </ul>
                      </li>
                    ))}
                  </ul>
                </details>
                <p className="pt-1">{t("deploy.dbChanges.noUndo")}</p>
              </div>
            )}
            {missingSecrets.map((name) => (
              <div
                className="flex items-center justify-between gap-3 rounded-lg border border-yellow-600/40 bg-yellow-500/10 p-3 text-sm"
                key={name}
              >
                <span className="min-w-0 break-words">
                  {fill(t("deploy.secret.missing"), { name })}
                </span>
                {canAddSecrets && (
                  <Button
                    disabled={publish.isPending}
                    onClick={() => setSecretToAdd(name)}
                    size="sm"
                    variant="outline"
                  >
                    {t("deploy.secret.add")}
                  </Button>
                )}
              </div>
            ))}
            <details className="text-sm">
              <summary className="cursor-pointer text-muted-foreground">
                {t("deploy.details")}
              </summary>
              <div className="grid gap-1 pt-2 text-muted-foreground">
                <p>
                  {fill(t("deploy.entrypoint"), {
                    entrypoint: inspection.entrypoint ?? "—",
                  })}
                </p>
                <p>
                  {formatBytes(inspection.expandedBytes, locale)}
                  {inspection.hosts.length > 0 &&
                    ` · ${t("deploy.inspect.hosts")}: ${inspection.hosts.join(", ")}`}
                  {inspection.base &&
                    ` · ${t("deploy.inspect.base")}: ${inspection.base}`}
                  {inspection.currentDefault &&
                    ` · ${t("deploy.inspect.currentDefault")}: ${inspection.currentDefault}`}
                </p>
              </div>
            </details>
          </>
        )}
        <div className="grid gap-1.5">
          <label className="text-sm font-medium" htmlFor="deploy-note">
            {t("deploy.note")}
          </label>
          <Input
            aria-describedby={stage.noteError ? noteErrorId : undefined}
            aria-invalid={stage.noteError ? true : undefined}
            disabled={publish.isPending}
            id="deploy-note"
            onChange={(event) =>
              setNote(cutNote(event.currentTarget.value))
            }
            onPaste={pasteNote}
            value={note}
          />
          <div className="flex items-start justify-between gap-3">
            <p
              className="text-sm text-destructive empty:hidden"
              id={noteErrorId}
              role="alert"
            >
              {stage.noteError ?? ""}
            </p>
            {noteLength >= NOTE_COUNT_FROM && (
              <p className="ml-auto text-xs text-muted-foreground">
                {noteLength}/{NOTE_LIMIT}
              </p>
            )}
          </div>
        </div>
        <DialogFooter>
          <Button
            disabled={publish.isPending}
            onClick={() => close(false)}
            variant="outline"
          >
            {t("deploy.cancel")}
          </Button>
          <Button
            disabled={
              !inspection || stage.inspecting || foreign || publish.isPending
            }
            onClick={() => publish.mutate()}
          >
            <UploadIcon />
            {publish.isPending ? t("deploy.deploying") : t("deploy.deploy")}
          </Button>
        </DialogFooter>
        {secretToAdd !== undefined && inspection && (
          <ValueDialog<unknown>
            canRecycle={false}
            description={t("secrets.dialog.description")}
            key={secretToAdd}
            masked
            name={secretToAdd}
            nameProblem={() => undefined}
            onClose={() => setSecretToAdd(undefined)}
            onSaved={() => {
              setSecretToAdd(undefined);
              // The vault has the secret now: the package is checked again.
              // The file and the note stay as they are, and the value never
              // comes back here — only the vault keeps it.
              if (stage.file) void stageFile(stage.file);
            }}
            recycleHint={t("values.restartHint")}
            recycleLabel={t("values.applyNow")}
            required
            save={(name, value) =>
              apiJson(
                apiKey,
                `/api/admin/workers/${encodeURIComponent(inspection.name)}/secrets/${encodeURIComponent(name)}`,
                {
                  body: JSON.stringify({ value }),
                  headers: { "content-type": "application/json" },
                  method: "PUT",
                },
              )
            }
            title={fill(t("deploy.secret.dialog"), { name: secretToAdd })}
          />
        )}
      </DialogContent>
    </Dialog>
  );
}
