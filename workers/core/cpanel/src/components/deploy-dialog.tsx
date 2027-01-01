import { useMutation } from "@tanstack/react-query";
import { Button } from "@edger/ui/components/ui/button";
import { Card, CardContent } from "@edger/ui/components/ui/card";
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
  FileArchiveIcon,
  RocketIcon,
  UploadCloudIcon,
} from "@edger/ui/icons/lucide";
import * as React from "react";

import {
  apiJson,
  can,
  type Principal,
} from "../lib/api";
import { formatBytes } from "../lib/format";
import { fill, type TranslationKey, useI18n } from "../lib/i18n";
import type { Target } from "../lib/route";
import { DeployResult, type InstalledWorker } from "./deploy-result";
import { ActionError } from "./live-state";

// The deploy dialog (EDG-221): the drop target, the package inspection, and
// the result. The list of applications mounts it; its result opens the page
// of the app, where the versions now live.

export interface InspectedPackage {
  adapter: string | null;
  base: string | null;
  currentDefault: string | null;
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

function bytesBody(bytes: Uint8Array): ArrayBuffer {
  return bytes.buffer.slice(
    bytes.byteOffset,
    bytes.byteOffset + bytes.byteLength,
  ) as ArrayBuffer;
}

export function DeployDialog({
  apiKey,
  appsUrl,
  onDeployed,
  onOpen,
  onOpenApp,
  onOpenChange,
  open,
  principal,
}: {
  apiKey: string;
  appsUrl?: string | null;
  onDeployed(): Promise<void>;
  onOpen(worker: Target, view: "files" | "logs"): void;
  /** Opens the Deployments screen of the app the package installed. */
  onOpenApp(name: string): void;
  onOpenChange(open: boolean): void;
  open: boolean;
  principal: Principal;
}) {
  const [installed, setInstalled] = React.useState<InstalledWorker>();
  const [stage, setStage] = React.useState<{
    error?: Error;
    file?: File;
    inspecting?: boolean;
    inspection?: InspectedPackage;
    zip?: Uint8Array;
  }>({});
  const [dragging, setDragging] = React.useState(false);
  const { locale, plural, t } = useI18n();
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
    // Nothing to deploy while the new file is read: the accepted one is gone.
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
  const deploy = useMutation({
    mutationFn: () =>
      apiJson<InstalledWorker>(
        apiKey,
        "/api/admin/workers/install",
        {
          body: stage.zip ? bytesBody(stage.zip) : undefined,
          headers: {
            "content-type": "application/zip",
            "x-edger-package-name": stage.file?.name ?? "app.zip",
          },
          method: "POST",
        },
      ),
    onSuccess: (answer) => {
      // The answer does not wait for the list, which is read again behind it.
      setInstalled(answer);
      setStage({});
      void onDeployed();
    },
    onMutate: () => setStage((current) => ({ ...current, error: undefined })),
    onError: (error) => setStage((current) => ({ ...current, error })),
  });
  function close() {
    if (deploy.isPending) return;
    inspectController.current?.abort();
    generation.current += 1;
    setStage({});
    setInstalled(undefined);
    onOpenChange(false);
  }
  if (installed) {
    const leaveFor = (go: () => void) => () => {
      close();
      go();
    };
    return (
      <Dialog onOpenChange={(next) => !next && close()} open={open}>
        <DialogContent className="sm:max-w-lg" closeLabel={t("dialog.close")}>
          <DialogHeader>
            <DialogTitle>{t("deploy.result.title")}</DialogTitle>
            <DialogDescription>
              {t("deploy.result.description")}
            </DialogDescription>
          </DialogHeader>
          <DeployResult appsUrl={appsUrl} installed={installed} />
          <DialogFooter className="flex-wrap">
            {can(principal, "observability:read") && (
              <Button
                onClick={leaveFor(() => onOpen(installed, "logs"))}
                variant="outline"
              >
                {t("workers.menu.viewLogs")}
              </Button>
            )}
            {can(principal, "files:read") && (
              <Button
                onClick={leaveFor(() => onOpen(installed, "files"))}
                variant="outline"
              >
                {t("workers.action.browseFiles")}
              </Button>
            )}
            <Button onClick={leaveFor(() => onOpenApp(installed.name))}>
              {t("deploy.result.show")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    );
  }
  return (
    <Dialog onOpenChange={(next) => !next && close()} open={open}>
      <DialogContent
        className="sm:max-w-lg"
        closeLabel={t("dialog.close")}
        onDragOver={(event) => event.preventDefault()}
        onDrop={(event) => event.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle>{t("deploy.title")}</DialogTitle>
          <DialogDescription>
            {t("deploy.description")}
          </DialogDescription>
        </DialogHeader>
        <button
          className={
            dragging
              ? "grid min-h-44 place-items-center rounded-xl border-2 border-dashed border-primary bg-accent/50 p-6 text-center transition-colors"
              : "grid min-h-44 place-items-center rounded-xl border-2 border-dashed p-6 text-center transition-colors hover:bg-accent/50"
          }
          onDragEnter={(event) => {
            event.preventDefault();
            event.dataTransfer.dropEffect = "copy";
            setDragging(true);
          }}
          onDragLeave={() => setDragging(false)}
          onDragOver={(event) => {
            event.preventDefault();
            event.dataTransfer.dropEffect = "copy";
            setDragging(true);
          }}
          onDrop={(event) => {
            event.preventDefault();
            setDragging(false);
            const file = event.dataTransfer.files[0];
            if (!file) return;
            if (!file.name.toLowerCase().endsWith(".zip")) {
              generation.current += 1;
              inspectController.current?.abort();
              setStage({ error: new Error(t("deploy.error.onlyZip")), file });
              return;
            }
            void stageFile(file);
          }}
          onClick={() => input.current?.click()}
          type="button"
        >
          <span>
            <UploadCloudIcon className="mx-auto mb-2 size-8 text-muted-foreground" />
            <strong className="block text-sm">
              {t("deploy.drop")}
            </strong>
            <small className="text-muted-foreground">
              {t("deploy.limit")}
            </small>
            {stage.file && (
              <span className="mt-2 block text-sm break-all">{stage.file.name}</span>
            )}
          </span>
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
        </button>
        <ActionError className="rounded-lg border border-destructive/30 bg-destructive/10 p-3 text-red-700 dark:text-destructive" error={stage.error}>
          {stage.error?.message}
        </ActionError>
        {stage.inspecting && (
          <p role="status" className="text-sm text-muted-foreground">
            {t("deploy.inspecting")}
          </p>
        )}
        {stage.inspection && (
          <Card>
            <CardContent className="grid gap-2 p-4">
              <div className="flex items-center gap-2">
                <FileArchiveIcon className="size-5 text-primary" />
                <strong>
                  {stage.inspection.name}@{stage.inspection.version}
                </strong>
              </div>
              <p className="text-sm text-muted-foreground">
                {fill(t("deploy.entrypoint"), { entrypoint: stage.inspection.entrypoint ?? "—" })} ·{" "}
                {plural(
                  stage.inspection.files,
                  "deploy.files.one",
                  "deploy.files.other",
                )}{" "}
                ·{" "}
                {formatBytes(stage.inspection.expandedBytes, locale)}
              </p>
              {stage.inspection.hosts.length > 0 && (
                <p className="text-sm text-muted-foreground">
                  {t("deploy.inspect.hosts")}: {stage.inspection.hosts.join(", ")}
                </p>
              )}
              {stage.inspection.base && (
                <p className="text-sm text-muted-foreground">
                  {t("deploy.inspect.base")}: {stage.inspection.base}
                </p>
              )}
              {stage.inspection.currentDefault && (
                <p className="text-sm text-muted-foreground">
                  {t("deploy.inspect.currentDefault")}:{" "}
                  {stage.inspection.currentDefault}
                </p>
              )}
              {stage.inspection.warnings.length > 0 && (
                <ul className="list-disc pl-5 text-sm">
                  {stage.inspection.warnings.map((warning) => (
                    <li key={warning.code}>
                      {t(
                        (INSPECT_WARNING_KEYS[warning.code] ??
                          "deploy.inspect.unknown") as TranslationKey,
                      )}
                      {warning.names && warning.names.length > 0
                        ? `: ${warning.names.join(", ")}`
                        : ""}
                    </li>
                  ))}
                </ul>
              )}
            </CardContent>
          </Card>
        )}
        <DialogFooter>
          <Button
            disabled={deploy.isPending}
            onClick={close}
            variant="outline"
          >
            {t("deploy.cancel")}
          </Button>
          <Button
            disabled={!stage.inspection || stage.inspecting || deploy.isPending}
            onClick={() => deploy.mutate()}
          >
            <RocketIcon />
            {deploy.isPending ? t("deploy.deploying") : t("deploy.deploy")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
