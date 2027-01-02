import { useEffect, useRef, useState } from "react";

import type { RemoteAccessRequest, RemoteAccessState } from "@open-codex-ui/opencodex-protocol";

import type { RootStore } from "../../stores/RootStore";

interface RemoteAccessControls {
  state: RemoteAccessState | null;
  isLoading: boolean;
  isUpdating: boolean;
  send(request: RemoteAccessRequest): Promise<boolean>;
}

/** Loads the local relay state and applies confirmed changes to the current panel. */
export function useRemoteAccess(store: RootStore, pollInterval?: number): RemoteAccessControls {
  const [state, setState] = useState<RemoteAccessState | null>(null);
  const [isLoading, setIsLoading] = useState(true);
  const [isUpdating, setIsUpdating] = useState(false);
  const writing = useRef(false);
  const revision = useRef(0);

  useEffect(() => {
    if (isUpdating) return;
    let active = true;
    let reading = false;

    /** Keeps one read in flight and ignores snapshots superseded by a local change. */
    async function refresh(): Promise<void> {
      if (reading || writing.current) return;
      reading = true;
      const requestRevision = revision.current;
      try {
        const next = await store.request<RemoteAccessState>({ type: "remoteAccess.read" });
        if (active && requestRevision === revision.current) setState(next);
      } catch {
        // The shared request boundary handles application errors.
      } finally {
        if (active) setIsLoading(false);
        reading = false;
      }
    }

    void refresh();
    const timer = pollInterval === undefined ? undefined : window.setInterval(() => void refresh(), pollInterval);
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, [store, isUpdating, pollInterval]);

  /** Applies a single desktop action and returns whether the daemon confirmed it. */
  async function send(request: RemoteAccessRequest): Promise<boolean> {
    if (writing.current) return false;
    writing.current = true;
    revision.current += 1;
    setIsUpdating(true);
    try {
      setState(await store.request<RemoteAccessState>(request));
      return true;
    } catch {
      return false;
    } finally {
      writing.current = false;
      setIsUpdating(false);
    }
  }

  return { state, isLoading, isUpdating, send };
}
