import type {
  DaemonApplicationWorkerOpen, DaemonApplicationWorkerReady, DaemonSourceCatalogEntry,
  OpenCodexDictationInput, OpenCodexRequest
} from "@open-codex-ui/opencodex-protocol";
import { normalizeSavedSettings, SettingsStore } from "../settingsStore.js";
import { ApplicationPipe } from "./ApplicationPipe.js";
import { DaemonSourceProcesses } from "./DaemonSourceProcesses.js";
import type { DesktopBackend, DesktopBackendOptions } from "./DesktopBackend.js";
import { LegacyDesktopBackend } from "./LegacyDesktopBackend.js";

/** Opens the stable Node.js backend directly in the Electron main process. */
export async function openLegacyDesktopBackend(options: DesktopBackendOptions): Promise<DesktopBackend> {
  const store = new SettingsStore(options.open.userDataPath);
  const settings = await store.load();
  return await LegacyDesktopBackend.start(settings, options, (next) => store.save(next));
}

/** Runs remaining TypeScript services on private pipes owned by the Rust daemon. */
async function serve(): Promise<void> {
  delete process.env.ELECTRON_RUN_AS_NODE;
  console.log = console.error;
  console.info = console.error;
  console.debug = console.error;
  let openingBackend: Promise<LegacyDesktopBackend> | undefined;
  const pipe: ApplicationPipe = new ApplicationPipe(process.stdin, process.stdout, {
    notice: (notice) => sourceProcesses.notice(notice),
    async request(method, params) {
      if (method === "open" && openingBackend === undefined) {
        const open = params as DaemonApplicationWorkerOpen;
        const settings = normalizeSavedSettings(open.rawSettings);
        openingBackend = LegacyDesktopBackend.start(settings, {
          open,
          host: (request) => pipe.request("host.request", request),
          notice: (notice) => pipe.notify(notice)
        }, (next) => pipe.request("settings.save", next), open.daemonPath,
        {
          publishProjectCatalog: () => pipe.request<boolean>("catalog.publish"),
          readSourceCatalog: () => pipe.request<DaemonSourceCatalogEntry[] | null>("catalog.sources"),
          sourceProcessLauncher: sourceProcesses.launcher
        });
        const backend = await openingBackend;
        return { settings, cacheAvailable: backend.cacheAvailable } satisfies DaemonApplicationWorkerReady;
      }
      if (openingBackend === undefined) throw new Error("The application backend is not open.");
      const backend = await openingBackend;
      switch (method) {
        case "request": return await backend.request(params as OpenCodexRequest);
        case "activity": return await backend.activity();
        case "renderer.reset": await backend.resetRenderer(); return;
        case "dictation.transcribe": return await backend.dictation.transcribe(params as OpenCodexDictationInput);
        case "dictation.cancel": await backend.dictation.cancel(params as string); return;
        case "error.report": {
          const { request, message } = params as { request: OpenCodexRequest; message: string };
          backend.reportError(request, new Error(message));
          return;
        }
        default: throw new Error("Unknown application worker method.");
      }
    }
  });
  const sourceProcesses = new DaemonSourceProcesses(pipe);
  await pipe.closed;
  sourceProcesses.disconnect();
  const backend = await openingBackend;
  await backend?.dispose();
}

if (require.main === module) {
  void serve().catch((error: unknown) => {
    console.error(`[OpenCodexUI] Backend worker shutdown failed: ${String(error)}`);
    process.exitCode = 1;
  });
}
