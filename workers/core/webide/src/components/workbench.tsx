import {
  useQuery,
  useQueryClient,
  type UseQueryResult,
} from "@tanstack/react-query";
import * as React from "react";
import { flushSync } from "react-dom";

import { Badge } from "@edger/ui/components/ui/badge";
import { Button } from "@edger/ui/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@edger/ui/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@edger/ui/components/ui/dropdown-menu";
import { Input } from "@edger/ui/components/ui/input";
import {
  InputGroup,
  InputGroupButton,
  InputGroupInput,
} from "@edger/ui/components/ui/input-group";
import { Label } from "@edger/ui/components/ui/label";
import { ScrollArea } from "@edger/ui/components/ui/scroll-area";
import {
  Sortable,
  SortableContent,
  SortableItem,
  SortableItemHandle,
} from "@edger/ui/components/ui/sortable";
import { Switch } from "@edger/ui/components/ui/switch";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@edger/ui/components/ui/tooltip";
import {
  CheckIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CircleAlertIcon,
  Code2Icon,
  ExternalLinkIcon,
  EyeIcon,
  FileIcon,
  FilePlusIcon,
  FolderIcon,
  FolderOpenIcon,
  FolderPlusIcon,
  ListIcon,
  MoreVerticalIcon,
  PanelBottomIcon,
  RefreshCwIcon,
  SearchIcon,
  SettingsIcon,
  TerminalIcon,
  Trash2Icon,
  UploadIcon,
  WebhookIcon,
  XIcon,
} from "@edger/ui/icons/lucide";
import { useTheme } from "@edger/ui/lib/theme";
import { cn } from "@edger/ui/lib/utils";

import {
  highlightCode,
  languageFor,
  lintDocument,
  MAX_PROBLEMS,
  type ProjectSearch,
  type SearchMatch,
  searchProjectFiles,
} from "../editor-tools.js";
import {
  createSettingsSnapshot,
  isPathExcluded,
  readUserSettings,
  resolveSettings,
  type FullSettings,
  type PartialSettings,
  type SettingsScope,
  unsetPartialSetting,
  updatePartialSettings,
  USER_SETTINGS_KEY,
} from "../lib/settings";
import { appsUrlQuery, previewAddress } from "../lib/apps-url";
import {
  followProject,
  type LoadedProject,
  loadProject,
  type Project,
  type ProjectChange,
  recordChange,
  saveProject,
  updateProject,
  validateFilePath,
  validateProject,
} from "../lib/projects";
import {
  getPublication,
  logLine,
  MAX_DEPLOYMENTS,
  publishProject,
  subscribeToPublication,
} from "../lib/publish";
import { SettingsDialog } from "./settings-dialog";

const FOOTER_TABS = ["problems", "logs", "terminal", "deployments"] as const;
type FooterTab = (typeof FOOTER_TABS)[number];
type FileDialog = {
  kind: "file" | "folder" | "rename-file" | "rename-folder";
  path?: string;
} | null;

function readStored<T>(key: string, fallback: T): T {
  try {
    return JSON.parse(localStorage.getItem(key) ?? "null") ?? fallback;
  } catch {
    return fallback;
  }
}

function workbenchStateKey(id: string) {
  return `edger.webide.workbench.${id}`;
}

function FileTypeIcon({ path }: { path: string }) {
  const extension = path.split(".").pop()?.toLowerCase();
  if (["html", "htm"].includes(extension ?? ""))
    return <Code2Icon className="size-4 text-orange-500" />;
  if (["yaml", "yml", "json"].includes(extension ?? ""))
    return <ListIcon className="size-4 text-rose-500" />;
  if (["js", "jsx", "mjs", "ts", "tsx"].includes(extension ?? ""))
    return <Code2Icon className="size-4 text-amber-500" />;
  return <FileIcon className="size-4 text-muted-foreground" />;
}

function ActionButton({
  label,
  pressed,
  children,
  className,
  ...props
}: React.ComponentProps<typeof Button> & { label: string; pressed?: boolean }) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            aria-label={label}
            aria-pressed={pressed}
            className={cn(pressed && "bg-accent text-accent-foreground", className)}
            size="icon-sm"
            variant="ghost"
            {...props}
          />
        }
      >
        {children}
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

/** The most commands and answers that the terminal keeps. */
const MAX_TERMINAL_LINES = 100;

/** Where the count of a tab stops. The logs have no limit. */
const FOOTER_LIMITS: Record<FooterTab, number> = {
  deployments: MAX_DEPLOYMENTS,
  logs: Number.POSITIVE_INFINITY,
  problems: MAX_PROBLEMS,
  terminal: MAX_TERMINAL_LINES,
};

/** How many matches of one file the list shows. */
const SHOWN_MATCHES = 20;

/** A count, and whether it stopped before the end. */
function counted(count: number, one: string, more: boolean) {
  return `${count} ${one}${count === 1 ? "" : "s"}${more ? " or more" : ""}`;
}

function searchSummary({
  matchCount,
  moreFiles,
  results,
  truncated,
}: ProjectSearch) {
  if (matchCount === 0)
    return truncated
      ? "No results in the part that was searched. Some lines are too long for this expression."
      : "No results.";
  return `${counted(matchCount, "result", truncated)} in ${counted(results.length, "file", moreFiles)}.`;
}

/** The line of a match, from a little before it, so the narrow list shows the match. */
function MatchedText({ match }: { match: SearchMatch }) {
  const before = [...match.text.slice(0, match.start).trimStart()];
  return (
    <>
      {before.length > 12 ? `…${before.slice(-10).join("")}` : before.join("")}
      <mark className="rounded-sm bg-primary/20 text-foreground dark:bg-primary/60">
        {match.text.slice(match.start, match.end)}
      </mark>
      {match.text.slice(match.end).trimEnd()}
    </>
  );
}

/** Why the Preview has no address yet, or an address that could not be checked again. */
function AppsAddress({ query }: { query: UseQueryResult<string | null> }) {
  return (
    <div className="flex max-w-sm flex-col items-start gap-2 text-sm">
      {query.isError ? (
        <p className="text-red-700" role="alert">
          The address of the apps could not be read. {query.error.message}
        </p>
      ) : (
        <p role="status">
          {query.errorUpdateCount
            ? "Trying again…"
            : "Reading the address of the apps…"}
        </p>
      )}
      {/* It stays during the next attempt, and so does the focus. */}
      {query.errorUpdateCount > 0 && (
        <Button
          className="border-neutral-300 bg-white text-black hover:bg-neutral-100 hover:text-black dark:border-neutral-300 dark:bg-white dark:hover:bg-neutral-100"
          onClick={() => void query.refetch()}
          size="sm"
          variant="outline"
        >
          Try again
        </Button>
      )}
    </div>
  );
}

type TreeNode = {
  children: TreeNode[];
  folder: boolean;
  name: string;
  path: string;
};
function buildTree(project: Project, excluded: string[]): TreeNode[] {
  const root: TreeNode = { children: [], folder: true, name: "", path: "" };
  const folders = new Set(project.folders);
  Object.keys(project.files).forEach((path) =>
    path
      .split("/")
      .slice(0, -1)
      .forEach((_part, index, parts) =>
        folders.add(parts.slice(0, index + 1).join("/")),
      ),
  );
  const nodes = new Map<string, TreeNode>([["", root]]);
  [...folders].sort().forEach((path) => {
    if (isPathExcluded(path, excluded)) return;
    const parts = path.split("/");
    const node = {
      children: [],
      folder: true,
      name: parts.at(-1) ?? path,
      path,
    };
    nodes.set(path, node);
    nodes.get(parts.slice(0, -1).join("/"))?.children.push(node);
  });
  Object.keys(project.files)
    .sort()
    .forEach((path) => {
      if (isPathExcluded(path, excluded)) return;
      const parts = path.split("/");
      nodes.get(parts.slice(0, -1).join("/"))?.children.push({
        children: [],
        folder: false,
        name: parts.at(-1) ?? path,
        path,
      });
    });
  const sort = (children: TreeNode[]): TreeNode[] =>
    children
      .sort(
        (a, b) =>
          Number(b.folder) - Number(a.folder) || a.name.localeCompare(b.name),
      )
      .map((node): TreeNode => ({ ...node, children: sort(node.children) }));
  return sort(root.children);
}

let openings = 0;

export function Workbench({
  projectId,
  onHome,
}: {
  projectId: string;
  onHome(): void;
}) {
  // A key of its own for each opening, so the cache never answers with the copy
  // of the opening before, which may miss later edits.
  const [opening] = React.useState(() => (openings += 1));
  const projectQuery = useQuery({
    queryKey: ["webide", "project", projectId, opening],
    queryFn: () => loadProject(projectId),
    // The projects are in this browser: they open without a network too.
    networkMode: "always",
    gcTime: 0,
    staleTime: 0,
  });
  if (projectQuery.isLoading)
    return (
      <div className="grid min-h-screen place-items-center text-muted-foreground">
        Opening workspace…
      </div>
    );
  if (!projectQuery.data)
    return (
      <div className="grid min-h-screen place-items-center gap-3">
        <p>Project not found.</p>
        <Button onClick={onHome}>Back to dashboard</Button>
      </div>
    );
  return (
    <LoadedWorkbench
      key={projectId}
      initial={projectQuery.data}
      onHome={onHome}
    />
  );
}

function LoadedWorkbench({
  initial,
  onHome,
}: {
  initial: LoadedProject;
  onHome(): void;
}) {
  const [loaded] = React.useState(initial);
  const initialProject = loaded.project;
  const queryClient = useQueryClient();
  const saved = readStored<{ openTabs?: string[]; selected?: string }>(
    workbenchStateKey(initialProject.id),
    {},
  );
  const initialSelected =
    saved.selected && initialProject.files[saved.selected] !== undefined
      ? saved.selected
      : initialProject.selected;
  const initialTabs = (
    saved.openTabs ??
    initialProject.openTabs ?? [initialSelected]
  ).filter((path) => initialProject.files[path] !== undefined);
  const [project, setProject] = React.useState(() =>
    structuredClone(initialProject),
  );
  const [selected, setSelected] = React.useState(
    initialTabs.includes(initialSelected)
      ? initialSelected
      : (initialTabs[0] ?? Object.keys(project.files)[0]),
  );
  const [openTabs, setOpenTabs] = React.useState(
    initialTabs.length ? initialTabs : [selected],
  );
  const [footerOrder, setFooterOrder] = React.useState<FooterTab[]>(() => {
    const stored = readStored<FooterTab[]>("edger.webide.footerOrder", [
      ...FOOTER_TABS,
    ]);
    return [
      ...new Set([
        ...stored.filter((tab) => FOOTER_TABS.includes(tab)),
        ...FOOTER_TABS,
      ]),
    ] as FooterTab[];
  });
  const [footerTab, setFooterTab] = React.useState<FooterTab>("logs");
  const [footerVisible, setFooterVisible] = React.useState(
    () => localStorage.getItem("edger.webide.footerVisible") !== "false",
  );
  const [previewVisible, setPreviewVisible] = React.useState(
    () => localStorage.getItem("edger.webide.previewVisible") !== "false",
  );
  const [sidebar, setSidebar] = React.useState<"files" | "search">("files");
  const [search, setSearch] = React.useState("");
  const [caseSensitive, setCaseSensitive] = React.useState(false);
  const [regex, setRegex] = React.useState(false);
  const [collapsed, setCollapsed] = React.useState<Set<string>>(
    () => new Set(),
  );
  const [settingsOpen, setSettingsOpen] = React.useState(false);
  const [userSettings, setUserSettings] = React.useState(readUserSettings);
  const [fileDialog, setFileDialog] = React.useState<FileDialog>(null);
  const [fileDialogValue, setFileDialogValue] = React.useState("");
  const [fileDialogError, setFileDialogError] = React.useState("");
  const [terminalHistory, setTerminalHistory] = React.useState<
    Array<{ kind?: string; prompt?: boolean; text: string }>
  >([]);
  const [terminalInput, setTerminalInput] = React.useState("");
  const [message, setMessage] = React.useState("Draft ready");
  /** Why the last deploy or validation failed. A new object for each failure. */
  const [failure, setFailure] = React.useState<{ message: string } | null>(
    null,
  );
  const [refreshKey, setRefreshKey] = React.useState(0);
  const publication = React.useSyncExternalStore(
    subscribeToPublication,
    getPublication,
  );
  const publishing = publication?.outcome === null;
  const appsUrl = useQuery(appsUrlQuery);
  // Empty until the address of the apps is known: the path alone could open
  // on the host of the console, where no app answers.
  const previewUrl = appsUrl.data === undefined
    ? ""
    : previewAddress(project.previewUrl, appsUrl.data);
  const { refetch: readAppsUrl } = appsUrl;
  const deployed = publication?.outcome?.ok ? publication.outcome : null;
  React.useEffect(() => {
    if (deployed) void readAppsUrl();
  }, [deployed, readAppsUrl]);
  const deploySteps =
    publication?.projectId === project.id ? publication.steps : [];
  const { setTheme } = useTheme();
  const saveReady = React.useRef(false);
  const saveTimer = React.useRef<number>(undefined);
  const unsaved = React.useRef(false);
  // The newest state, also for what runs outside of a render.
  const latest = React.useRef(project);
  const view = React.useRef({ openTabs, selected });
  view.current = { openTabs, selected };
  const editorRef = React.useRef<HTMLTextAreaElement>(null);
  const searchRef = React.useRef<HTMLInputElement>(null);
  const failureRef = React.useRef<HTMLParagraphElement>(null);
  const startedFrom = React.useRef<Element | null>(null);
  const syntaxRef = React.useRef<HTMLPreElement>(null);
  const linesRef = React.useRef<HTMLDivElement>(null);

  const settings = React.useMemo(
    () => resolveSettings(userSettings, project.settings),
    [project.settings, userSettings],
  );
  const snapshot = React.useMemo(
    () => createSettingsSnapshot(userSettings, project.settings, true),
    [project.settings, userSettings],
  );
  const source = project.files[selected] ?? "";
  const diagnostics = React.useMemo(
    () => lintDocument(selected, source, project.files),
    [project.files, selected, source],
  );
  const searchableFiles = React.useMemo(
    () =>
      Object.fromEntries(
        Object.entries(project.files).filter(
          ([path]) => !isPathExcluded(path, settings.files.exclude),
        ),
      ),
    [project.files, settings.files.exclude],
  );
  const searchResult = React.useMemo(
    () => searchProjectFiles(searchableFiles, search, { caseSensitive, regex }),
    [caseSensitive, regex, search, searchableFiles],
  );
  const tree = React.useMemo(
    () => buildTree(project, settings.files.exclude),
    [project, settings.files.exclude],
  );

  React.useEffect(() => {
    setTheme(settings.workbench.theme);
  }, [setTheme, settings.workbench.theme]);
  React.useEffect(() => {
    setPreviewVisible(settings.workbench.previewVisible);
  }, [settings.workbench.previewVisible]);
  React.useEffect(() => {
    setFooterVisible(settings.workbench.panelVisible);
  }, [settings.workbench.panelVisible]);
  React.useEffect(() => {
    document.documentElement.style.setProperty(
      "--editor-font-family",
      settings.editor.fontFamily,
    );
    document.documentElement.style.setProperty(
      "--editor-font-size",
      `${settings.editor.fontSize}px`,
    );
    document.documentElement.style.setProperty(
      "--editor-tab-size",
      String(settings.editor.tabSize),
    );
  }, [settings.editor]);
  const changeProject = React.useCallback((change: ProjectChange) => {
    latest.current = change(latest.current);
    setProject(latest.current);
  }, []);
  const saveNow = React.useCallback(async () => {
    window.clearTimeout(saveTimer.current);
    unsaved.current = false;
    try {
      await saveProject({ ...latest.current, ...view.current });
      if (!unsaved.current) setMessage("Draft saved locally");
    } catch (reason) {
      unsaved.current = true;
      setMessage(reason instanceof Error ? reason.message : String(reason));
    }
  }, []);
  React.useEffect(
    () => followProject(loaded, changeProject),
    [changeProject, loaded],
  );
  // Only what the person changes starts an autosave: logs and deployments are
  // stored when they are recorded.
  React.useEffect(() => {
    localStorage.setItem(
      workbenchStateKey(project.id),
      JSON.stringify({ openTabs, selected }),
    );
    if (!saveReady.current) {
      saveReady.current = true;
      return;
    }
    unsaved.current = true;
    setMessage("Unsaved local changes");
    saveTimer.current = window.setTimeout(
      () => void saveNow(),
      settings.files.autoSaveDelay,
    );
    return () => window.clearTimeout(saveTimer.current);
  }, [
    openTabs,
    project.files,
    project.folders,
    project.id,
    project.settings,
    saveNow,
    selected,
    settings.files.autoSaveDelay,
  ]);
  // Leaving for another project must not drop the edit that waits for the autosave.
  React.useLayoutEffect(
    () => () => {
      if (!unsaved.current) return;
      unsaved.current = false;
      const draft = { ...latest.current, ...view.current };
      updateProject(draft.id, () => draft).catch((reason) =>
        console.error("The draft was not saved", reason),
      );
    },
    [],
  );
  React.useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (!(event.ctrlKey || event.metaKey) || event.altKey || event.shiftKey)
        return;
      if (event.key.toLowerCase() !== "s") return;
      event.preventDefault();
      if (!event.repeat) void saveNow();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [saveNow]);
  const openSearch = React.useCallback(() => {
    // The field must be on the page before it can have the focus.
    flushSync(() => setSidebar("search"));
    searchRef.current?.focus({ preventScroll: true });
    searchRef.current?.select();
  }, []);
  const dialogOpen = settingsOpen || fileDialog !== null;
  React.useEffect(() => {
    if (dialogOpen) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (!(event.ctrlKey || event.metaKey) || !event.shiftKey || event.altKey)
        return;
      if (event.key.toLowerCase() !== "f") return;
      event.preventDefault();
      openSearch();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [dialogOpen, openSearch]);
  // The focus goes to the message from the button that started it, never from
  // where the person is writing by then. role="alert" announces it anyway.
  React.useEffect(() => {
    const active = document.activeElement;
    if (
      failure &&
      (active === document.body ||
        (active instanceof HTMLButtonElement && active === startedFrom.current))
    )
      failureRef.current?.focus({ preventScroll: true });
  }, [failure]);

  // Every control that deploys calls this. publishProject refuses a second
  // publication by itself; the disabled buttons only show it.
  function deploy() {
    const publishing = publishProject(latest.current, {
      preserveLogs: settings.logs.preserveAcrossRestarts,
    });
    if (publishing) {
      startedFrom.current = document.activeElement;
      setFailure(null);
    }
    void publishing?.then(() =>
      queryClient.invalidateQueries({ queryKey: ["webide", "projects"] }),
    );
    return Boolean(publishing);
  }
  const outcome =
    publication?.projectId === project.id ? publication.outcome : null;
  const shownOutcome = React.useRef(outcome);
  React.useEffect(() => {
    if (!outcome || shownOutcome.current === outcome) return;
    shownOutcome.current = outcome;
    setMessage(outcome.ok ? outcome.message : "Deploy failed");
    if (!outcome.ok) setFailure({ message: outcome.message });
    setFooterTab(outcome.ok ? "deployments" : "logs");
    setFooterVisible(true);
    if (outcome.ok && settings.preview.autoPreview) {
      setPreviewVisible(true);
      setRefreshKey((value) => value + 1);
    }
  }, [outcome, settings.preview.autoPreview]);

  function validate() {
    let error = "";
    try {
      validateProject(latest.current);
    } catch (reason) {
      error = reason instanceof Error ? reason.message : String(reason);
    }
    startedFrom.current = document.activeElement;
    setMessage(error ? "Validation failed" : "Validation passed");
    setFailure(error ? { message: error } : null);
    setFooterTab("logs");
    setFooterVisible(true);
    const line = error
      ? logLine("VALIDATE", "error", error)
      : logLine("VALIDATE", "success", "Project validation passed.");
    recordChange(project.id, (current) => ({
      ...current,
      logs: [...current.logs, line],
    })).catch((reason) =>
      setMessage(reason instanceof Error ? reason.message : String(reason)),
    );
  }

  function selectFile(path: string) {
    setSelected(path);
    setOpenTabs((tabs) => (tabs.includes(path) ? tabs : [...tabs, path]));
  }
  /** Opens a file with the cursor at a line, in the middle of the editor. */
  function openAt(path: string, line: number, column = 0) {
    // The editor must have the text of this file before it can have the cursor.
    flushSync(() => selectFile(path));
    const editor = editorRef.current;
    if (!editor) return;
    // Its own text, where every line ends with one character.
    const before = editor.value.split("\n").slice(0, line - 1);
    const at = before.reduce((sum, text) => sum + text.length + 1, column);
    editor.setSelectionRange(at, at);
    // The browser brings the cursor to the screen; how far is up to it.
    editor.blur();
    editor.focus();
    if (settings.editor.wordWrap) return;
    const lineHeight = Number.parseFloat(getComputedStyle(editor).lineHeight);
    editor.scrollTop = (line - 0.5) * lineHeight - editor.clientHeight / 2;
  }
  function closeTab(path: string) {
    setOpenTabs((tabs) => {
      const next = tabs.filter((tab) => tab !== path);
      if (selected === path)
        setSelected(
          next.at(Math.max(0, tabs.indexOf(path) - 1)) ?? next[0] ?? "",
        );
      return next;
    });
  }
  function updateFile(value: string) {
    changeProject((current) => ({
      ...current,
      files: { ...current.files, [selected]: value },
    }));
  }
  function updateSetting<
    Group extends keyof FullSettings,
    Name extends keyof FullSettings[Group],
  >(
    scope: SettingsScope,
    group: Group,
    name: Name,
    value: FullSettings[Group][Name],
  ) {
    if (scope === "user") {
      setUserSettings((current) => {
        const next = updatePartialSettings(current, group, name, value);
        localStorage.setItem(USER_SETTINGS_KEY, JSON.stringify(next));
        return next;
      });
    } else
      changeProject((current) => ({
        ...current,
        settings: updatePartialSettings(
          current.settings as PartialSettings,
          group,
          name,
          value,
        ),
      }));
  }
  function resetSetting<
    Group extends keyof FullSettings,
    Name extends keyof FullSettings[Group],
  >(scope: SettingsScope, group: Group, name: Name) {
    if (scope === "user") {
      setUserSettings((current) => {
        const next = unsetPartialSetting(current, group, name);
        localStorage.setItem(USER_SETTINGS_KEY, JSON.stringify(next));
        return next;
      });
    } else
      changeProject((current) => ({
        ...current,
        settings: unsetPartialSetting(
          current.settings as PartialSettings,
          group,
          name,
        ),
      }));
  }
  function openFileDialog(
    kind: NonNullable<FileDialog>["kind"],
    path?: string,
  ) {
    setFileDialog({ kind, path });
    setFileDialogValue(path?.split("/").at(-1) ?? "");
    setFileDialogError("");
  }
  function applyFileDialog() {
    if (!fileDialog) return;
    try {
      const value = fileDialogValue.trim();
      if (!value) throw new Error("A name is required.");
      const oldPath = fileDialog.path ?? "";
      const parent = oldPath.includes("/")
        ? oldPath.slice(0, oldPath.lastIndexOf("/"))
        : "";
      const nextPath =
        fileDialog.kind.startsWith("rename") && parent
          ? `${parent}/${value}`
          : value;
      validateFilePath(nextPath);
      if (fileDialog.kind === "file") {
        if (project.files[nextPath] !== undefined)
          throw new Error("A file with this path already exists.");
        changeProject((current) => ({
          ...current,
          files: { ...current.files, [nextPath]: "" },
        }));
        selectFile(nextPath);
      } else if (fileDialog.kind === "folder") {
        if (project.folders.includes(nextPath))
          throw new Error("A folder with this path already exists.");
        changeProject((current) => ({
          ...current,
          folders: [...current.folders, nextPath],
        }));
      } else if (fileDialog.kind === "rename-file") {
        if (project.files[nextPath] !== undefined)
          throw new Error("A file with this path already exists.");
        const files = { ...project.files, [nextPath]: project.files[oldPath] };
        delete files[oldPath];
        changeProject((current) => ({ ...current, files }));
        setOpenTabs((tabs) =>
          tabs.map((tab) => (tab === oldPath ? nextPath : tab)),
        );
        if (selected === oldPath) setSelected(nextPath);
      } else {
        const files = Object.fromEntries(
          Object.entries(project.files).map(([path, content]) => [
            path === oldPath || path.startsWith(`${oldPath}/`)
              ? `${nextPath}${path.slice(oldPath.length)}`
              : path,
            content,
          ]),
        );
        changeProject((current) => ({
          ...current,
          files,
          folders: current.folders.map((folder) =>
            folder === oldPath || folder.startsWith(`${oldPath}/`)
              ? `${nextPath}${folder.slice(oldPath.length)}`
              : folder,
          ),
        }));
      }
      setFileDialog(null);
    } catch (reason) {
      setFileDialogError(
        reason instanceof Error ? reason.message : String(reason),
      );
    }
  }
  function removePath(node: TreeNode) {
    if (node.folder) {
      const files = Object.fromEntries(
        Object.entries(project.files).filter(
          ([path]) => path !== node.path && !path.startsWith(`${node.path}/`),
        ),
      );
      changeProject((current) => ({
        ...current,
        files,
        folders: current.folders.filter(
          (folder) =>
            folder !== node.path && !folder.startsWith(`${node.path}/`),
        ),
      }));
      setOpenTabs((tabs) => tabs.filter((path) => files[path] !== undefined));
    } else {
      const files = { ...project.files };
      delete files[node.path];
      changeProject((current) => ({ ...current, files }));
      closeTab(node.path);
    }
  }
  function runCommand(event: React.FormEvent) {
    event.preventDefault();
    const command = terminalInput.trim();
    if (!command) return;
    const history = [...terminalHistory, { prompt: true, text: command }];
    const output = (text: string, kind = "") => history.push({ kind, text });
    if (command === "help")
      output(
        "Available: help, validate, deploy, preview, files, status, clear",
      );
    else if (command === "files")
      output(Object.keys(project.files).sort().join("\n"));
    else if (command === "status")
      output(
        `project=${project.name}\nversion=${project.version}\npreview=${previewUrl || project.previewUrl || "not deployed"}`,
      );
    else if (command === "preview")
      output(
        previewUrl ||
          project.previewUrl ||
          "No successful deployment available.",
      );
    else if (command === "validate") {
      try {
        const value = validateProject(project);
        output(`Valid: ${value.name}@${value.version}`, "success");
      } catch (reason) {
        output(
          reason instanceof Error ? reason.message : String(reason),
          "error",
        );
      }
    } else if (command === "deploy") {
      if (deploy()) output("Starting explicit EdgeR deployment…");
      else output("A deployment is already in progress.", "error");
    } else if (command === "clear") history.splice(0);
    else output(`Unknown command: ${command}. Type help.`, "error");
    setTerminalHistory(history.slice(-MAX_TERMINAL_LINES));
    setTerminalInput("");
  }
  function syncEditorScroll() {
    if (!editorRef.current) return;
    if (syntaxRef.current) {
      syntaxRef.current.scrollTop = editorRef.current.scrollTop;
      syntaxRef.current.scrollLeft = editorRef.current.scrollLeft;
    }
    if (linesRef.current)
      linesRef.current.scrollTop = editorRef.current.scrollTop;
  }

  const renderTree = (nodes: TreeNode[], depth = 0): React.ReactNode =>
    nodes.map((node) => {
      const isCollapsed = collapsed.has(node.path);
      return (
        <React.Fragment key={node.path}>
          <div
            className="group flex h-7 items-center rounded-md text-sm hover:bg-accent"
            style={{ paddingLeft: `${depth * 12 + 4}px` }}
          >
            <button
              className="flex min-w-0 flex-1 items-center gap-1.5 text-left"
              onClick={() =>
                node.folder
                  ? setCollapsed((current) => {
                      const next = new Set(current);
                      next.has(node.path)
                        ? next.delete(node.path)
                        : next.add(node.path);
                      return next;
                    })
                  : selectFile(node.path)
              }
              type="button"
            >
              {node.folder ? (
                <>
                  {isCollapsed ? (
                    <ChevronRightIcon className="size-3.5" />
                  ) : (
                    <ChevronDownIcon className="size-3.5" />
                  )}{" "}
                  {isCollapsed ? (
                    <FolderIcon className="size-4 text-primary" />
                  ) : (
                    <FolderOpenIcon className="size-4 text-primary" />
                  )}
                </>
              ) : (
                <>
                  <span className="w-3.5" />
                  <FileTypeIcon path={node.path} />
                </>
              )}
              <span className="truncate">{node.name}</span>
            </button>
            <DropdownMenu>
              <DropdownMenuTrigger
                render={
                  <Button
                    aria-label={`Actions for ${node.name}`}
                    className="opacity-0 group-hover:opacity-100"
                    size="icon-xs"
                    variant="ghost"
                  />
                }
              >
                <MoreVerticalIcon />
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                <DropdownMenuItem
                  onClick={() =>
                    openFileDialog(
                      node.folder ? "rename-folder" : "rename-file",
                      node.path,
                    )
                  }
                >
                  Rename…
                </DropdownMenuItem>
                <DropdownMenuSeparator />
                <DropdownMenuItem
                  variant="destructive"
                  onClick={() => removePath(node)}
                >
                  <Trash2Icon /> Delete
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
          {node.folder && !isCollapsed && renderTree(node.children, depth + 1)}
        </React.Fragment>
      );
    });

  const footerCounts: Record<FooterTab, number> = {
    problems: diagnostics.length,
    logs: project.logs.length,
    terminal: terminalHistory.length,
    deployments: project.deployments.length,
  };
  return (
    <main className="grid h-screen min-h-0 grid-cols-[minmax(0,1fr)] grid-rows-[2.5rem_auto_minmax(0,1fr)] overflow-hidden bg-background text-foreground">
      <header className="flex items-center gap-3 border-b bg-card pr-2">
        <div className="flex h-full w-12 shrink-0 items-center border-r pl-2">
          <ActionButton label="Dashboard" onClick={onHome}>
            <WebhookIcon className="size-5 text-primary dark:text-white" />
          </ActionButton>
        </div>
        <div className="flex min-w-0 items-baseline gap-2">
          <strong className="truncate text-sm">{project.name}</strong>
          <span className="shrink-0 text-xs text-muted-foreground">
            {project.type} · {project.version}
          </span>
        </div>
        <span className="ml-auto truncate text-xs text-muted-foreground">
          {message}
        </span>
        {/* Without the editor there is no Preview and no panel to show. */}
        <ActionButton
          className="max-sm:hidden"
          label={previewVisible ? "Hide preview" : "Show preview"}
          pressed={previewVisible}
          onClick={() => {
            updateSetting(
              "user",
              "workbench",
              "previewVisible",
              !previewVisible,
            );
          }}
        >
          <EyeIcon />
        </ActionButton>
        <ActionButton
          className="max-sm:hidden"
          label={footerVisible ? "Hide panel" : "Show panel"}
          pressed={footerVisible}
          onClick={() => {
            updateSetting(
              "user",
              "workbench",
              "panelVisible",
              !footerVisible,
            );
          }}
        >
          <PanelBottomIcon />
        </ActionButton>
        <ActionButton
          label="Validate project"
          onClick={validate}
        >
          <CheckIcon />
        </ActionButton>
        <ActionButton
          label="Deploy project"
          disabled={publishing}
          onClick={deploy}
        >
          <UploadIcon />
        </ActionButton>
      </header>

      <div className="min-w-0">
        {failure && (
          <div className="flex items-start gap-2 border-b border-destructive/30 bg-destructive/10 px-3 py-1.5 text-sm text-red-700 dark:text-destructive">
            <p
              className="min-w-0 flex-1 break-words rounded-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
              ref={failureRef}
              role="alert"
              tabIndex={-1}
            >
              {failure.message}
            </p>
            <Button
              aria-label="Dismiss message"
              onClick={() => setFailure(null)}
              size="icon-xs"
              variant="ghost"
            >
              <XIcon />
            </Button>
          </div>
        )}
      </div>

      <div className="grid min-h-0 grid-cols-[3rem_14rem_minmax(0,1fr)]">
        <aside className="flex min-h-0 flex-col items-center border-r bg-sidebar py-1 text-sidebar-foreground">
          <ActionButton
            label="Explorer"
            pressed={sidebar === "files"}
            onClick={() => setSidebar("files")}
          >
            <FileIcon className="size-5" />
          </ActionButton>
          <ActionButton
            label="Search"
            pressed={sidebar === "search"}
            onClick={openSearch}
          >
            <SearchIcon className="size-5" />
          </ActionButton>
          <div className="mt-auto">
            <ActionButton
              label="Settings"
              onClick={() => setSettingsOpen(true)}
            >
              <SettingsIcon className="size-5" />
            </ActionButton>
          </div>
        </aside>

        <ScrollArea
          className="min-h-0 border-r bg-sidebar text-sidebar-foreground"
          viewportClassName="p-2"
        >
          {sidebar === "files" ? (
            <>
              <div className="mb-2 flex h-7 items-center gap-1 px-1">
                <strong className="text-xs font-medium">EXPLORER</strong>
                <span className="ml-auto" />
                <ActionButton
                  label="New file"
                  onClick={() => openFileDialog("file")}
                >
                  <FilePlusIcon />
                </ActionButton>
                <ActionButton
                  label="New folder"
                  onClick={() => openFileDialog("folder")}
                >
                  <FolderPlusIcon />
                </ActionButton>
              </div>
              {renderTree(tree)}
            </>
          ) : (
            <>
              <strong className="mb-2 block px-1 text-xs font-medium">
                SEARCH
              </strong>
              <InputGroup>
                <InputGroupInput
                  aria-label="Search project files"
                  ref={searchRef}
                  value={search}
                  onChange={(event) => setSearch(event.currentTarget.value)}
                />
                <InputGroupButton
                  aria-label="Match case"
                  aria-pressed={caseSensitive}
                  className={caseSensitive ? "bg-accent" : ""}
                  onClick={() => setCaseSensitive((value) => !value)}
                >
                  Aa
                </InputGroupButton>
                <InputGroupButton
                  aria-label="Use regular expression"
                  aria-pressed={regex}
                  className={regex ? "bg-accent" : ""}
                  onClick={() => setRegex((value) => !value)}
                >
                  .*
                </InputGroupButton>
              </InputGroup>
              {searchResult.error && (
                <p className="mt-2 text-xs text-destructive" role="alert">
                  {searchResult.error}
                </p>
              )}
              {/* Always on the page, so a screen reader announces its text. */}
              <p className="mt-2 text-xs" role="status">
                {search && !searchResult.error && searchSummary(searchResult)}
              </p>
              <div className="mt-2 flex flex-col gap-2">
                {searchResult.results.map((result) => (
                  <div key={result.path}>
                    <button
                      className="w-full truncate text-left text-xs font-medium"
                      onClick={() => {
                        const [first] = result.matches;
                        openAt(result.path, first.line, first.start);
                      }}
                      type="button"
                    >
                      {result.path}
                    </button>
                    {result.matches.slice(0, SHOWN_MATCHES).map((match) => (
                      <button
                        className="block w-full truncate rounded px-2 py-1 text-left font-mono text-xs hover:bg-accent"
                        key={`${match.line}-${match.start}`}
                        onClick={() =>
                          openAt(result.path, match.line, match.start)
                        }
                        type="button"
                      >
                        <span className="mr-2 text-foreground/70">{match.line}</span>
                        <MatchedText match={match} />
                      </button>
                    ))}
                    {result.matches.length > SHOWN_MATCHES && (
                      <p className="px-2 py-1 text-xs">
                        {result.matches.length - SHOWN_MATCHES}{" "}
                        {result.truncated ? "or more" : "more"} in this file
                      </p>
                    )}
                  </div>
                ))}
              </div>
            </>
          )}
        </ScrollArea>

        <p className="p-3 text-sm sm:hidden">
          The editor needs a wider window, of 640 px or more.
        </p>
        <section
          className={`grid min-h-0 max-sm:hidden ${footerVisible ? "grid-rows-[minmax(0,1fr)_16rem]" : "grid-rows-[minmax(0,1fr)_0]"}`}
        >
          <div
            className={`grid min-h-0 ${previewVisible ? "grid-cols-[minmax(0,3fr)_minmax(18rem,2fr)]" : "grid-cols-1"}`}
          >
            <section className="grid min-h-0 grid-rows-[2.5rem_minmax(0,1fr)_1.5rem] overflow-hidden bg-[#111216] text-[#e7e7ea]">
              <Sortable
                orientation="horizontal"
                value={openTabs}
                onValueChange={(tabs) => setOpenTabs(tabs)}
              >
                <ScrollArea
                  className="h-10 bg-[#18191f]"
                  scrollbars="horizontal"
                >
                  <SortableContent className="flex h-10 w-max min-w-full">
                    {openTabs.map((path) => (
                      <SortableItem
                        className={cn(
                          "flex h-10 min-w-32 max-w-48 items-center border-r border-white/10",
                          path === selected
                            ? "border-t-[3px] border-t-primary bg-[#111216]"
                            : "border-b border-b-white/10 text-white/60",
                        )}
                        key={path}
                        value={path}
                      >
                        <SortableItemHandle asChild>
                          <button
                            className="flex min-w-0 flex-1 items-center gap-2 px-3"
                            onClick={() => setSelected(path)}
                            title={path}
                            type="button"
                          >
                            <FileTypeIcon path={path} />
                            <span className="truncate">
                              {path.split("/").at(-1)}
                            </span>
                          </button>
                        </SortableItemHandle>
                        <Button
                          aria-label={`Close ${path}`}
                          className="text-white/40 hover:bg-white/10 hover:text-white/70"
                          size="icon-xs"
                          variant="ghost"
                          onClick={(event) => {
                            event.stopPropagation();
                            closeTab(path);
                          }}
                        >
                          <XIcon />
                        </Button>
                      </SortableItem>
                    ))}
                    <div
                      aria-hidden
                      className="h-10 min-w-0 flex-1 border-b border-white/10"
                    />
                  </SortableContent>
                </ScrollArea>
              </Sortable>
              <div
                className={`relative grid min-h-0 overflow-hidden font-mono ${settings.editor.wordWrap ? "grid-cols-1" : "grid-cols-[3rem_minmax(0,1fr)]"}`}
                style={{
                  fontFamily: "var(--editor-font-family)",
                  fontSize: "var(--editor-font-size)",
                  lineHeight: 1.55,
                }}
              >
                {settings.editor.lineNumbers && !settings.editor.wordWrap && (
                  <div
                    className="overflow-hidden border-r border-white/10 bg-[#0d0e11] py-2 text-right text-white/35"
                    ref={linesRef}
                  >
                    {source.split("\n").map((_line, index) => (
                      <span className="block pr-3" key={index}>
                        {index + 1}
                      </span>
                    ))}
                  </div>
                )}
                <div className="relative min-h-0 overflow-hidden">
                  <pre
                    aria-hidden
                    className={`pointer-events-none absolute inset-0 overflow-hidden whitespace-pre p-2 ${settings.editor.wordWrap ? "whitespace-pre-wrap break-all" : ""}`}
                    dangerouslySetInnerHTML={{
                      __html: highlightCode(selected, source),
                    }}
                    ref={syntaxRef}
                  />
                  <textarea
                    aria-label={`${selected} editor`}
                    className={`absolute inset-0 size-full resize-none overflow-auto whitespace-pre border-0 bg-transparent p-2 text-transparent caret-white outline-none selection:bg-primary/40 ${settings.editor.wordWrap ? "whitespace-pre-wrap break-all" : ""}`}
                    onChange={(event) => updateFile(event.currentTarget.value)}
                    onScroll={syncEditorScroll}
                    onKeyDown={(event) => {
                      if (event.key === "Tab") {
                        event.preventDefault();
                        const target = event.currentTarget;
                        const start = target.selectionStart;
                        const value = `${target.value.slice(0, start)}${" ".repeat(settings.editor.tabSize)}${target.value.slice(target.selectionEnd)}`;
                        updateFile(value);
                        requestAnimationFrame(() => {
                          target.selectionStart = target.selectionEnd =
                            start + settings.editor.tabSize;
                        });
                      }
                    }}
                    ref={editorRef}
                    spellCheck={false}
                    value={source}
                  />
                </div>
              </div>
              <footer className="flex items-center bg-primary px-3 text-[11px] text-primary-foreground">
                <button
                  onClick={() => {
                    setFooterTab("problems");
                    setFooterVisible(true);
                  }}
                  type="button"
                >
                  {diagnostics.length
                    ? counted(
                        diagnostics.length,
                        "problem",
                        diagnostics.length >= MAX_PROBLEMS,
                      )
                    : "No problems"}
                </button>
                <span className="ml-auto">
                  {languageFor(selected)} · Spaces: {settings.editor.tabSize} ·
                  UTF-8
                </span>
              </footer>
            </section>

            {previewVisible && (
              <aside className="grid min-h-0 grid-rows-[2.5rem_auto_minmax(0,1fr)] border-l bg-white text-black">
                <header className="flex items-center gap-2 border-b px-3 text-sm">
                  <strong>Preview</strong>
                  <span className="ml-auto" />
                  <ActionButton
                    label="Refresh preview"
                    disabled={!previewUrl}
                    onClick={() => {
                      setRefreshKey((value) => value + 1);
                      void readAppsUrl();
                    }}
                  >
                    <RefreshCwIcon />
                  </ActionButton>
                  <ActionButton
                    label="Open preview"
                    disabled={!previewUrl}
                    onClick={() =>
                      previewUrl &&
                      window.open(previewUrl, "_blank", "noopener,noreferrer")
                    }
                  >
                    <ExternalLinkIcon />
                  </ActionButton>
                </header>
                <div>
                  {previewUrl && appsUrl.isError && (
                    <div className="border-b px-3 py-2">
                      <AppsAddress query={appsUrl} />
                    </div>
                  )}
                </div>
                {previewUrl ? (
                  <iframe
                    className="size-full border-0"
                    key={refreshKey}
                    // Isolated origin: never add allow-same-origin here.
                    sandbox="allow-forms allow-modals allow-popups allow-scripts"
                    src={previewUrl}
                    title="Deployed project preview"
                  />
                ) : project.previewUrl ? (
                  <div className="grid place-items-center p-8">
                    <AppsAddress query={appsUrl} />
                  </div>
                ) : (
                  <div className="grid place-items-center bg-muted/30 p-8 text-center">
                    <div>
                      <EyeIcon className="mx-auto mb-3 size-6 text-muted-foreground" />
                      <h3 className="font-heading font-medium">
                        No deployment to preview
                      </h3>
                      <p className="mt-1 max-w-sm text-sm text-muted-foreground">
                        Autosave stores only the draft. Deploy explicitly to
                        update this panel.
                      </p>
                      <Button
                        className="mt-4"
                        disabled={publishing}
                        onClick={deploy}
                      >
                        Deploy project
                      </Button>
                    </div>
                  </div>
                )}
              </aside>
            )}
          </div>

          <section className="min-h-0 overflow-hidden border-t bg-card">
            <div className="flex h-9 items-center border-b px-2">
              <Sortable
                orientation="horizontal"
                value={footerOrder}
                onValueChange={(tabs) => {
                  setFooterOrder(tabs);
                  localStorage.setItem(
                    "edger.webide.footerOrder",
                    JSON.stringify(tabs),
                  );
                }}
              >
                <SortableContent className="flex h-full items-center">
                  {footerOrder.map((tab) => (
                    <SortableItem className="h-full" key={tab} value={tab}>
                      <SortableItemHandle asChild>
                        <Button
                          className={cn(
                            "h-full rounded-none border-0 border-b-2 bg-transparent shadow-none hover:bg-transparent",
                            footerTab === tab
                              ? "border-primary text-foreground"
                              : "border-transparent text-muted-foreground",
                          )}
                          onClick={() => setFooterTab(tab)}
                          variant="ghost"
                        >
                          {tab === "problems" ? (
                            <CircleAlertIcon />
                          ) : tab === "terminal" ? (
                            <TerminalIcon />
                          ) : tab === "deployments" ? (
                            <UploadIcon />
                          ) : (
                            <ListIcon />
                          )}
                          <span className="capitalize">{tab}</span>
                          {footerCounts[tab] > 0 && (
                            <Badge variant="secondary">
                              {footerCounts[tab]}
                              {footerCounts[tab] >= FOOTER_LIMITS[tab] && "+"}
                            </Badge>
                          )}
                        </Button>
                      </SortableItemHandle>
                    </SortableItem>
                  ))}
                </SortableContent>
              </Sortable>
              <span className="ml-auto" />
              <Label className="mr-2 flex items-center gap-2 text-xs text-muted-foreground">
                <Switch
                  checked={settings.logs.preserveAcrossRestarts}
                  onCheckedChange={(checked) =>
                    updateSetting(
                      "workspace",
                      "logs",
                      "preserveAcrossRestarts",
                      checked,
                    )
                  }
                />
                Preserve logs across restarts
              </Label>
            </div>
            <ScrollArea
              className="h-[calc(100%-2.25rem)] font-mono text-xs"
              viewportClassName="p-3"
            >
              {footerTab === "logs" &&
                project.logs.map((log, index) => (
                  <div
                    className="grid grid-cols-[5rem_6rem_minmax(0,1fr)] gap-3 py-1"
                    key={`${log.at}-${index}`}
                  >
                    <time className="text-muted-foreground">
                      {new Date(log.at).toLocaleTimeString()}
                    </time>
                    <span className="text-primary">{log.source}</span>
                    <span>{log.message}</span>
                  </div>
                ))}
              {footerTab === "problems" &&
                (diagnostics.length ? (
                  diagnostics.map((diagnostic, index) => (
                    <button
                      className="flex w-full items-start gap-3 rounded p-2 text-left hover:bg-accent"
                      key={`${diagnostic.line}-${index}`}
                      onClick={() =>
                        openAt(selected, diagnostic.line, diagnostic.column)
                      }
                      type="button"
                    >
                      <CircleAlertIcon className="size-4 text-destructive" />
                      <span>
                        Ln {diagnostic.line}: {diagnostic.message}
                      </span>
                    </button>
                  ))
                ) : (
                  <p className="text-muted-foreground">
                    No problems detected in {selected}.
                  </p>
                ))}
              {footerTab === "deployments" && (
                <div className="flex flex-col gap-2">
                  {deploySteps.length > 0 && (
                    <div className="mb-2 flex flex-wrap gap-2">
                      {deploySteps.map((step) => (
                        <Badge
                          key={step.label}
                          variant={
                            step.status === "failed"
                              ? "destructive"
                              : step.status === "done"
                                ? "secondary"
                                : "outline"
                          }
                        >
                          {step.label}: {step.status}
                        </Badge>
                      ))}
                    </div>
                  )}
                  {project.deployments.map((deployment, index) => (
                    <div
                      className="rounded border p-2"
                      key={`${deployment.at}-${index}`}
                    >
                      <strong>{deployment.status}</strong>
                      <span className="ml-3 text-muted-foreground">
                        {new Date(deployment.at).toLocaleString()}
                      </span>
                      {deployment.status === "Failed" && (
                        <p className="mt-1 text-destructive">
                          {deployment.message}
                        </p>
                      )}
                    </div>
                  ))}
                  {project.deployments.length === 0 && (
                    <p className="text-muted-foreground">No deployments yet.</p>
                  )}
                </div>
              )}
              {footerTab === "terminal" && (
                <div className="flex h-full flex-col">
                  <div className="flex-1 whitespace-pre-wrap">
                    {terminalHistory.map((entry, index) => (
                      <div
                        className={
                          entry.kind === "error"
                            ? "text-destructive"
                            : entry.kind === "success"
                              ? "text-primary"
                              : ""
                        }
                        key={index}
                      >
                        {entry.prompt ? "> " : ""}
                        {entry.text}
                      </div>
                    ))}
                  </div>
                  <form
                    className="flex items-center gap-2 border-t pt-2"
                    onSubmit={runCommand}
                  >
                    <span>&gt;</span>
                    <Input
                      className="h-7 border-0 font-mono shadow-none"
                      aria-label="Terminal command"
                      value={terminalInput}
                      onChange={(event) =>
                        setTerminalInput(event.currentTarget.value)
                      }
                    />
                  </form>
                </div>
              )}
            </ScrollArea>
          </section>
        </section>
      </div>

      <SettingsDialog
        onOpenChange={setSettingsOpen}
        onReset={resetSetting}
        onSet={updateSetting}
        open={settingsOpen}
        snapshot={snapshot}
      />
      <Dialog
        open={Boolean(fileDialog)}
        onOpenChange={(open) => {
          if (!open) setFileDialog(null);
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>
              {fileDialog?.kind.includes("rename")
                ? "Rename"
                : fileDialog?.kind === "folder"
                  ? "New folder"
                  : "New file"}
            </DialogTitle>
            <DialogDescription>
              Paths are relative to the project root.
            </DialogDescription>
          </DialogHeader>
          <div className="grid gap-2">
            <Label htmlFor="file-path">Name or path</Label>
            <Input
              autoFocus
              id="file-path"
              value={fileDialogValue}
              onChange={(event) =>
                setFileDialogValue(event.currentTarget.value)
              }
              onKeyDown={(event) => {
                if (event.key === "Enter") applyFileDialog();
              }}
            />
          </div>
          {fileDialogError && (
            <p className="text-sm text-destructive">{fileDialogError}</p>
          )}
          <DialogFooter>
            <Button variant="outline" onClick={() => setFileDialog(null)}>
              Cancel
            </Button>
            <Button onClick={applyFileDialog}>Apply</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </main>
  );
}
