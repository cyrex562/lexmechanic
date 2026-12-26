// Remote access (T37), as the desktop app reports it: other devices signing in to
// this library over Tailscale or the local network. The commands behind these types
// are in app/src-tauri/src/remote_access.rs; there is nothing here in a browser tab.

import { tauriInvoke } from "../tauri";

export type RemoteMode = "tailscale" | "lan";

/** What the user chose; `last_error` is why the last attempt to turn it on failed. */
export interface RemoteAccessSettings {
  enabled: boolean;
  port: number;
  mode: RemoteMode;
  trusted_host: string;
  listen_on: string;
  browse_roots: string[];
  last_error: string | null;
}

export interface RemoteAccessStatus {
  settings: RemoteAccessSettings;
  /** The port the server is on now, if one is running. */
  running_port: number | null;
  /** The server is accepting connections. */
  listening: boolean;
  /** The running server was started with remote access on. */
  active: boolean;
  user_count: number;
  serve_command: string;
  url: string | null;
  /** Currently opened library folder in the desktop app, automatically included as a browse root. */
  library_path?: string | null;
}

export interface RemoteUser {
  name: string;
  readonly: boolean;
}

export const DEFAULT_REMOTE_PORT = 8080;

/**
 * The one command to run, once, to publish the server on the tailnet. The app
 * never runs it: it changes the owner's network configuration.
 */
export function serveCommand(port: number): string {
  return `tailscale serve --bg --https=443 http://127.0.0.1:${port}`;
}

/** Where other devices go; null until there is enough to say. */
export function remoteUrl(s: Pick<RemoteAccessSettings, "mode" | "trusted_host" | "port">): string | null {
  const host = s.trusted_host.trim();
  if (s.mode === "tailscale") return host ? `https://${host}/` : null;
  return `http://${host || "<this machine's address>"}:${s.port}/`;
}

/** One line: is the server up, and is the trusted host configured. */
export function statusLine(status: RemoteAccessStatus | null): string {
  if (!status) return "";
  const s = status.settings;
  if (!s.enabled) return status.active ? "Remote access is being turned off." : "Remote access is off. This library is reachable from this computer only.";
  const server = status.active && status.listening ? `Server listening on port ${s.port}.` : status.running_port === null ? "The server is not running." : "The server has not restarted with these settings yet.";
  const host = s.mode === "tailscale" ? (s.trusted_host ? `Trusted host: ${s.trusted_host}.` : "Trusted host not set.") : "Local network: plain HTTP.";
  return `${server} ${host}`;
}

/** Why Enable cannot be applied, or null. The app refuses the same cases. */
export function enableBlocker(s: RemoteAccessSettings, userCount: number): string | null {
  if (!s.enabled) return null;
  if (userCount === 0) return "Add a user first: remote devices sign in with a user name and password.";
  if (s.mode === "tailscale" && !s.trusted_host.trim()) return "Enter this computer's Tailscale name.";
  if (!Number.isInteger(s.port) || s.port < 1024 || s.port > 65535) return "Choose a port from 1024 to 65535.";
  return null;
}

export const getRemoteAccess = () => tauriInvoke<RemoteAccessStatus>("get_remote_access");
export const saveRemoteAccess = (settings: RemoteAccessSettings) => tauriInvoke<RemoteAccessStatus>("save_remote_access", { settings });
export const detectTailscaleHost = () => tauriInvoke<string | null>("detect_tailscale_host");
export const listRemoteUsers = () => tauriInvoke<RemoteUser[]>("remote_users_list");
export const addRemoteUser = (name: string, password: string, readonly: boolean) => tauriInvoke<RemoteUser[]>("remote_users_add", { name, password, readonly });
export const removeRemoteUser = (name: string) => tauriInvoke<RemoteUser[]>("remote_users_remove", { name });
export const setRemoteUserPassword = (name: string, password: string) => tauriInvoke<void>("remote_users_set_password", { name, password });
export const setRemoteUserReadonly = (name: string, readonly: boolean) => tauriInvoke<RemoteUser[]>("remote_users_set_readonly", { name, readonly });
export const pickBrowseRootFolder = () => tauriInvoke<string | null>("pick_folder");
