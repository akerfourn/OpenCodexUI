/** Selects the default scope of read access for a paired account. */
export type RemoteProjectSharingMode = "selected" | "allExceptExcluded";

/** Local controls for the Rust daemon's opt-in relay connection. */
export type RemoteAccessRequest =
  | { type: "remoteAccess.read" }
  | { type: "remoteAccess.begin"; relayUrl: string; label: string }
  | { type: "remoteAccess.cancel" }
  | { type: "remoteAccess.activate"; enabled: boolean }
  | { type: "remoteAccess.autoConnect"; enabled: boolean }
  | { type: "remoteAccess.connect" }
  | { type: "remoteAccess.disconnect" }
  | { type: "remoteAccess.setSharingMode"; mode: RemoteProjectSharingMode }
  | { type: "remoteAccess.setCommandDetailsSharing"; enabled: boolean }
  | { type: "remoteAccess.shareProject"; projectId: string; sourceId?: string; enabled: boolean }
  | { type: "remoteAccess.unpair" };

export type RemoteAccessConnection = "disconnected" | "connecting" | "online" | "reconnecting" |
  "revoked" | "replaced";

/** Public status safe to display in the local renderer. */
export interface RemoteAccessState {
  connection: RemoteAccessConnection;
  sharingMode: RemoteProjectSharingMode;
  shareCommandDetails: boolean;
  sharedProjectIds: string[];
  pending: {
    relayUrl: string;
    userCode: string;
    account: string | null;
    unavailable: boolean;
  } | null;
  paired: {
    relayUrl: string;
    label: string;
    account: string;
    autoConnect: boolean;
  } | null;
}
