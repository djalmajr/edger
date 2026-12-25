import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { NuqsAdapter } from "nuqs/adapters/react";
import { StrictMode, useSyncExternalStore } from "react";
import { createRoot } from "react-dom/client";

import { TooltipProvider } from "@edger/ui/components/ui/tooltip";
import { ThemeProvider } from "@edger/ui/lib/theme";
import "./app.css";
import { Dashboard } from "./components/dashboard";
import { Workbench } from "./components/workbench";

// Without a page load: a publication in progress must live through the change.
function openPage(search: string) {
  window.history.pushState(null, "", `${window.location.pathname}${search}`);
  window.dispatchEvent(new PopStateEvent("popstate"));
}

function followAddress(onChange: () => void) {
  window.addEventListener("popstate", onChange);
  return () => window.removeEventListener("popstate", onChange);
}

function WebIdeApp() {
  const search = useSyncExternalStore(
    followAddress,
    () => window.location.search,
  );
  const projectId = new URLSearchParams(search).get("project");
  if (!projectId) {
    return (
      <Dashboard
        onOpenProject={(id) => openPage(`?project=${encodeURIComponent(id)}`)}
      />
    );
  }
  return (
    <Workbench
      key={projectId}
      projectId={projectId}
      onHome={() => openPage("")}
    />
  );
}

const rootRoute = createRootRoute({ component: WebIdeApp });
// The mount comes from the runtime-injected <base href> — "/apps/webide"
// behind a stripping proxy, "/webide" bare.
const workerBasePath = new URL(document.baseURI).pathname.replace(/\/+$/, "");
const router = createRouter({ routeTree: rootRoute, basepath: workerBasePath || "/webide" });

declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 10_000,
      refetchOnWindowFocus: true,
      refetchIntervalInBackground: false,
      retry: 1,
    },
  },
});

const root = document.getElementById("root");
if (!root) throw new Error("root element not found");

createRoot(root).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <NuqsAdapter>
        <ThemeProvider>
          <TooltipProvider delay={200}>
            <RouterProvider router={router} />
          </TooltipProvider>
        </ThemeProvider>
      </NuqsAdapter>
    </QueryClientProvider>
  </StrictMode>,
);
