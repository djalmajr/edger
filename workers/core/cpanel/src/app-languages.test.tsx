import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

// Root-app test: importing ./main mounts the REAL app. The Workers,
// Observability, Logs, Files and Deploy screens must appear whole in the
// language the console has chosen, and switching language with a screen
// open updates that screen without a reload.
const { configure, screen, within } = await import("@testing-library/react");
const { default: userEvent } = await import("@testing-library/user-event");
const { SESSION_KEY } = await import("./lib/api");

configure({ asyncUtilTimeout: 10000 });

const originalFetch = globalThis.fetch;

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    headers: { "content-type": "application/json" },
    status,
  });
}

// Dates relative to the day the test runs: a local noon today, the same
// clock time yesterday, and the same clock time in another year.
function localDate(daysBack: number, yearBack = 0) {
  const date = new Date();
  date.setHours(10, 11, 12, 0);
  date.setDate(date.getDate() - daysBack);
  date.setFullYear(date.getFullYear() - yearBack);
  return date;
}

const today = localDate(0);
const yesterday = localDate(1);
const oldYear = localDate(0, 1);

globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
  const { pathname } = new URL(String(input));
  if (pathname === "/api/admin/session")
    return jsonResponse({
      mustChangePassword: false,
      principal: { isRoot: true, name: "root", role: "admin" },
      tenantRoutingEnabled: false,
      weightedRoutingEnabled: false,
    });
  if (pathname === "/api/admin/deployments")
    return jsonResponse({ live: [] });
  if (pathname === "/api/admin/workers/shop/deployments")
    return jsonResponse({
      defaultVersion: "1.0.0",
      deployments: [],
      name: "shop",
      next: null,
      unrecorded: ["1.0.0"],
    });
  if (pathname.startsWith("/api/admin/observability/access"))
    return jsonResponse({ apps: [] });
  if (pathname === "/api/admin/workers/error-summary")
    return jsonResponse({ summary: {} });
  if (pathname === "/api/admin/workers")
    return jsonResponse({
      workers: [
        {
          kind: "fetch",
          name: "shop",
          origin: "user",
          source: "user",
          status: "enabled",
          version: "1.0.0",
          visibility: "public",
        },
        ...Array.from({ length: 19 }, (_, index) => ({
          kind: "fetch",
          name: `filler-${String(index + 1).padStart(2, "0")}`,
          origin: "user",
          source: "user",
          status: "enabled",
          version: "1.0.0",
          visibility: "public",
        })),
      ],
    });
  if (pathname === "/metrics/stats")
    return jsonResponse({
      pool: {},
      workers: [
        {
          activeProcesses: 2,
          health: { status: "healthy" },
          idleProcesses: 5,
          name: "shop",
          version: "1.0.0",
        },
      ],
    });
  if (pathname === "/api/admin/observability/series")
    return jsonResponse({
      partialWindow: false,
      points: [
        { durationP95Ms: 18, errorCount: 3, requestCount: 41, startMs: today.getTime() },
      ],
    });
  if (pathname === "/api/admin/observability/events")
    return jsonResponse({
      events: [
        {
          atMs: today.getTime(),
          id: "today",
          kind: "today-event",
          level: "info",
          outcome: "ok",
          worker: "shop",
          version: "1.0.0",
        },
        {
          atMs: yesterday.getTime(),
          id: "yesterday",
          kind: "yesterday-event",
          level: "warn",
          outcome: "ok",
          worker: "shop",
          version: "1.0.0",
        },
        {
          atMs: oldYear.getTime(),
          id: "old",
          kind: "old-event",
          level: "error",
          outcome: "failed",
          worker: "shop",
          version: "1.0.0",
        },
      ],
    });
  if (pathname === "/api/admin/workers/shop/files")
    return jsonResponse({ entries: [] });
  return jsonResponse({});
}) as typeof fetch;

localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "pt-BR");
sessionStorage.setItem(SESSION_KEY, "root-key");
await import("./main");

async function openWorkers(
  user: ReturnType<typeof userEvent.setup>,
  label: string,
) {
  await user.click(await screen.findByRole("button", { name: label }));
}

async function openShop(
  user: ReturnType<typeof userEvent.setup>,
  liveTitle: string,
  searchLabel: string,
) {
  // The search narrows the table to the one app: its name speaks the
  // screen's language, so these tests use it with the page in Portuguese
  // and in Spanish.
  await user.type(screen.getByLabelText(searchLabel), "shop");
  const link = await screen.findByRole("link", {
    name: /de shop$/,
  });
  await user.click(link);
  // The page of the app opens on its Deployments tab; the version that
  // answers carries the row menu.
  const card = (await screen.findByText(liveTitle)).closest<HTMLElement>(
    '[data-slot="card"]',
  ) as HTMLElement;
  if (!card) throw new Error("no card for the answering version");
  return card;
}

describe("Workers, Observability and Logs in Portuguese", () => {
  beforeAll(() => ensureAppDom());
  afterAll(() => {
    globalThis.fetch = originalFetch;
  });

  it("shows the applications list and the app page in Portuguese", async () => {
    const user = userEvent.setup();
    await openWorkers(user, "Aplicações");
    expect(screen.getByPlaceholderText("Buscar aplicação…")).toBeTruthy();
    expect(screen.getByLabelText("Buscar aplicação")).toBeTruthy();
    expect(
      screen.getAllByRole("button", { name: "Atualizar" }).length,
    ).toBeGreaterThan(0);
    expect(screen.getByRole("button", { name: "Publicar app" })).toBeTruthy();
    expect(screen.getByText("Aplicação")).toBeTruthy();
    // Twenty apps make two pages: the pagination speaks Portuguese,
    // including the buttons' aria-labels.
    expect(await screen.findByText("Página 1 de 2")).toBeTruthy();
    for (const label of [
      "Primeira página",
      "Página anterior",
      "Próxima página",
      "Última página",
      "Linhas por página",
    ]) {
      expect(screen.getByLabelText(label)).toBeTruthy();
    }
    await user.click(screen.getByLabelText("Próxima página"));
    expect(await screen.findByText("Página 2 de 2")).toBeTruthy();
    await user.click(screen.getByLabelText("Primeira página"));
    expect(await screen.findByText("Página 1 de 2")).toBeTruthy();

    // The page of the app carries the health and the version menu, in the
    // same language.
    const card = await openShop(user, "No ar agora", "Buscar aplicação");
    expect(within(card).getByText("Saudável")).toBeTruthy();
    await user.click(
      within(card).getByRole("button", { name: "Ações do worker" }),
    );
    expect(
      await screen.findByRole("menuitem", { name: "Observabilidade" }),
    ).toBeTruthy();
    expect(screen.getByRole("menuitem", { name: "Ver logs" })).toBeTruthy();
    expect(
      screen.getByRole("menuitem", { name: "Desabilitar versão" }),
    ).toBeTruthy();
    expect(
      screen.getByRole("menuitem", { name: "Excluir versão" }),
    ).toBeTruthy();

    // Files of the version, in the same language.
    await user.click(
      await screen.findByRole("menuitem", { name: "Ver arquivos" }),
    );
    await screen.findByText("Esta pasta está vazia.");
    expect(screen.getAllByText("Nome").length).toBeGreaterThan(0);
    expect(screen.getByText("Tamanho")).toBeTruthy();
  }, 30000);

  it("shows Observability and the publish dialog in Portuguese", async () => {
    const user = userEvent.setup();
    await openWorkers(user, "Aplicações");
    const card = await openShop(user, "No ar agora", "Buscar aplicação");
    await user.click(
      within(card).getByRole("button", { name: "Ações do worker" }),
    );
    await user.click(
      await screen.findByRole("menuitem", { name: "Observabilidade" }),
    );
    expect(await screen.findByText("Sinais do runtime")).toBeTruthy();
    expect(screen.getByText("Ao vivo · 5 minutos")).toBeTruthy();
    for (const label of ["Requisições", "Latência p95", "Erros", "Processos"]) {
      expect(screen.getByRole("group", { name: label })).toBeTruthy();
    }
    expect(
      screen.getByText("Séries curtas e limitadas coletadas por esta instância do EdgeR."),
    ).toBeTruthy();

    await user.click(screen.getByRole("button", { name: "Aplicações" }));
    await user.click(screen.getByRole("button", { name: "Publicar app" }));
    const dialog = await screen.findByRole("dialog");
    expect(
      within(dialog).getByText("Publicar uma versão"),
    ).toBeTruthy();
    expect(
      within(dialog).getByText(
        "Ela entra no ar assim que o pacote passa na conferência. A atual continua instalada, para voltar.",
      ),
    ).toBeTruthy();
    expect(
      within(dialog).getByText("Escolher arquivo"),
    ).toBeTruthy();
    expect(
      within(dialog).getByLabelText("O que mudou (opcional)"),
    ).toBeTruthy();
    expect(
      within(dialog).getByRole("button", { name: "Publicar" }),
    ).toBeTruthy();
    await user.click(within(dialog).getByRole("button", { name: "Cancelar" }));
    await screen.findByText("Publicar app");
  }, 30000);

  it("shows Logs in Portuguese, with the date of every event", async () => {
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "Observabilidade" }));
    await user.click(await screen.findByRole("tab", { name: "Logs" }));
    expect(await screen.findByText("Logs do runtime")).toBeTruthy();
    expect(
      screen.getByText(
        "Eventos operacionais limitados retidos por este processo do EdgeR.",
      ),
    ).toBeTruthy();
    const headers = screen
      .getAllByRole("columnheader")
      .map((header) => header.textContent);
    expect(headers).toEqual(
      expect.arrayContaining(["Data e hora", "Nível", "Worker", "Evento", "Resultado", "Duração"]),
    );
    expect(screen.getByLabelText("Buscar logs")).toBeTruthy();
    const rows = () =>
      screen
        .getAllByRole("row")
        .filter((row) => row.textContent?.includes("-event"));
    await screen.findByText("today-event");
    const todayRow = rows().find((row) => row.textContent?.includes("today-event"))!;
    expect(todayRow.querySelector("th")?.textContent).toBe(
      today.toLocaleString("pt-BR"),
    );
    const yesterdayRow = rows().find((row) => row.textContent?.includes("yesterday-event"))!;
    expect(yesterdayRow.querySelector("th")?.textContent).toBe(
      yesterday.toLocaleString("pt-BR"),
    );
    const oldRow = rows().find((row) => row.textContent?.includes("old-event"))!;
    expect(oldRow.querySelector("th")?.textContent).toBe(
      oldYear.toLocaleString("pt-BR"),
    );
  }, 30000);

  it("opens Event details in Portuguese", async () => {
    const user = userEvent.setup();
    const row = screen
      .getAllByRole("row")
      .find((candidate) => candidate.textContent?.includes("today-event"))!;
    await user.click(row);
    const sheet = await screen.findByRole("dialog");
    expect(within(sheet).getByText("Detalhes do evento")).toBeTruthy();
    expect(
      within(sheet).getByText(
        "Payload completo permitido retido por este processo do EdgeR.",
      ),
    ).toBeTruthy();
    expect(
      within(sheet).getByRole("button", { name: "Copiar JSON" }),
    ).toBeTruthy();
    await user.keyboard("{Escape}");
  }, 30000);

  it("switches to Spanish with the screen open and updates it", async () => {
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "Observabilidade" }));
    await user.click(await screen.findByRole("tab", { name: "Logs" }));
    await screen.findByText("Logs do runtime");
    await user.click(await screen.findByRole("button", { name: "Idioma" }));
    const spanish = await screen.findByRole("menuitemradio", {
      name: /Español/,
    });
    await user.click(spanish);

    // The Logs screen that was open now speaks Spanish, without a reload.
    expect(await screen.findByText("Logs del runtime")).toBeTruthy();
    const headers = screen
      .getAllByRole("columnheader")
      .map((header) => header.textContent);
    expect(headers).toEqual(
      expect.arrayContaining(["Fecha y hora", "Nivel", "Worker", "Evento", "Resultado", "Duración"]),
    );
    const todayRow = screen
      .getAllByRole("row")
      .find((candidate) => candidate.textContent?.includes("today-event"))!;
    expect(todayRow.querySelector("th")?.textContent).toBe(
      today.toLocaleString("es-ES"),
    );

    await user.click(screen.getByRole("button", { name: "Aplicaciones" }));
    expect(await screen.findByPlaceholderText("Buscar aplicación…")).toBeTruthy();
    expect(await screen.findByText("Página 1 de 2")).toBeTruthy();
    for (const label of [
      "Primera página",
      "Página anterior",
      "Página siguiente",
      "Última página",
      "Filas por página",
    ]) {
      expect(screen.getByLabelText(label)).toBeTruthy();
    }
    await user.click(screen.getByLabelText("Página siguiente"));
    expect(await screen.findByText("Página 2 de 2")).toBeTruthy();
    await user.click(screen.getByLabelText("Primera página"));
    expect(
      await screen.findByRole("button", { name: "Publicar app" }),
    ).toBeTruthy();
    expect(
      screen.getAllByRole("button", { name: "Actualizar" }).length,
    ).toBeGreaterThan(0);
    const card = await openShop(user, "En vivo ahora", "Buscar aplicación");
    await user.click(
      within(card).getByRole("button", { name: "Acciones del worker" }),
    );
    expect(
      await screen.findByRole("menuitem", { name: "Observabilidad" }),
    ).toBeTruthy();
    expect(screen.getByRole("menuitem", { name: "Ver logs" })).toBeTruthy();
    await user.click(
      await screen.findByRole("menuitem", { name: "Observabilidad" }),
    );
    expect(await screen.findByText("Señales del runtime")).toBeTruthy();
    expect(document.body.textContent).toContain("En vivo · 5 minutos");
    for (const label of ["Solicitudes", "Latencia p95", "Errores", "Procesos"]) {
      expect(screen.getByRole("group", { name: label })).toBeTruthy();
    }
    await user.click(screen.getByRole("button", { name: "Aplicaciones" }));
    await user.click(
      await screen.findByRole("button", { name: "Publicar app" }),
    );
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText("Publicar una versión")).toBeTruthy();
    expect(
      within(dialog).getByRole("button", { name: "Publicar" }),
    ).toBeTruthy();
  }, 30000);
});
