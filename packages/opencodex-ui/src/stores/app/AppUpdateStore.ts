import { action, makeObservable, observable, runInAction } from "mobx";

import type {
  OpenCodexAppUpdateState,
  OpenCodexEvent,
  OpenCodexRequest
} from "@open-codex-ui/opencodex-protocol";

import type { ApplicationErrorContext } from "./ApplicationErrorReporter";

/** Backend request capability required by application update actions. */
export type AppUpdateRequestPort = {
  /** Defers application restart until edited files have been resolved. */
  confirmFileClose?(proceed: () => void): void;
  /** Notifies the user and journals failures reported by the host installer. */
  reportError?(error: unknown, context: ApplicationErrorContext): void;
  request<TResponse = unknown>(request: OpenCodexRequest): Promise<TResponse>;
};

/**
 * Stores the host updater snapshot and exposes explicit check/download/install actions.
 */
export class AppUpdateStore {
  /** Latest update state received from the Electron host. */
  state: OpenCodexAppUpdateState = createInitialState();

  /** Whether the current error banner was dismissed in this renderer session. */
  isErrorDismissed = false;

  /** Prevents duplicate manual checks while a request is pending. */
  isChecking = false;

  /** Creates an application update store over the generic backend request port. */
  constructor(private readonly root: AppUpdateRequestPort) {
    makeObservable<AppUpdateStore, "root">(this, {
      root: false,
      state: observable,
      isErrorDismissed: observable,
      isChecking: observable,
      dismissError: action,
      handleEvent: action
    });
  }

  /** Loads the current host state after the renderer has bootstrapped. */
  async load(): Promise<void> {
    try {
      const state = await this.root.request<OpenCodexAppUpdateState>({ type: "app.update.state" });
      runInAction(() => {
        this.applyState(state);
      });
    } catch (error) {
      this.applyRequestError(error);
    }
  }

  /** Requests a provider check, bypassing the host cooldown for manual actions. */
  async check(): Promise<void> {
    if (this.isChecking || this.state.status === "installing") {
      return;
    }
    runInAction(() => {
      this.isChecking = true;
      this.isErrorDismissed = false;
    });
    try {
      const state = await this.root.request<OpenCodexAppUpdateState>({
        type: "app.update.check",
        force: true
      });
      runInAction(() => {
        this.applyState(state);
      });
    } catch (error) {
      this.applyRequestError(error);
    } finally {
      runInAction(() => { this.isChecking = false; });
    }
  }

  /** Starts an explicit update download. */
  async download(): Promise<void> {
    if (this.state.status === "installing") return;
    try {
      const state = await this.root.request<OpenCodexAppUpdateState>({ type: "app.update.download" });
      runInAction(() => {
        this.applyState(state);
      });
    } catch (error) {
      this.applyRequestError(error);
    }
  }

  /** Starts the explicit native install/relaunch sequence. */
  install(): void {
    if (!this.state.isSupported || this.state.status !== "downloaded") return;
    if (this.root.confirmFileClose !== undefined) {
      this.root.confirmFileClose(() => this.installConfirmed());
      return;
    }
    this.installConfirmed();
  }

  /** Starts installation only after unsaved documents have been resolved. */
  private installConfirmed(): void {
    if (!this.state.isSupported || this.state.status !== "downloaded") return;
    runInAction(() => {
      this.state = { ...this.state, status: "installing", errorMessage: null, progress: null };
    });
    void this.root.request<OpenCodexAppUpdateState>({ type: "app.update.install" })
      .then((state) => {
        runInAction(() => {
          // A native failure notification may precede the initial IPC acknowledgement.
          if (this.state.status === "installing") this.applyState(state);
        });
      })
      .catch((error: unknown) => {
        this.applyRequestError(error);
      });
  }

  /** Applies update events emitted asynchronously by the host process. */
  handleEvent(event: OpenCodexEvent): void {
    if (event.type !== "app.update.state") return;
    const state = event.state;
    const isInstallFailure = this.state.status === "installing" && state.status === "downloaded";
    this.applyState(state);
    if (isInstallFailure && state.errorMessage !== null) {
      this.root.reportError?.(state.errorMessage, { requestType: "app.update.install" });
    }
  }

  /** Hides the banner without discarding the host error or its diagnostics. */
  dismissError(): void {
    this.isErrorDismissed = true;
  }

  /** Replaces the local state with a detached protocol snapshot. */
  private applyState(state: OpenCodexAppUpdateState): void {
    if (state.status !== this.state.status || state.errorMessage !== this.state.errorMessage
      || state.checkedAt !== this.state.checkedAt) {
      this.isErrorDismissed = false;
    }
    this.state = {
      ...state,
      progress: state.progress === null ? null : { ...state.progress }
    };
  }

  /** Displays a transport failure in the same state channel as updater failures. */
  private applyRequestError(error: unknown): void {
    runInAction(() => {
      this.isErrorDismissed = false;
      this.state = {
        ...this.state,
        status: "error",
        errorMessage: error instanceof Error && error.message.length > 0
          ? error.message
          : String(error),
        progress: null
      };
    });
  }
}

/** Creates the conservative state used before the first host response. */
function createInitialState(): OpenCodexAppUpdateState {
  return {
    currentVersion: "",
    isSupported: false,
    status: "idle",
    availableVersion: null,
    releaseName: null,
    releaseDate: null,
    progress: null,
    errorMessage: null,
    checkedAt: null
  };
}
