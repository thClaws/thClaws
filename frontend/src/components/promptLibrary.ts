//! The organisation's prompt library (dev-plan/79 phase 3), read from the
//! chat composer. A hosted workspace sits on the same origin as the api, so
//! the browser's own session cookie answers; the desktop window asks the
//! engine, which holds the cloud token (`room_api`). Anywhere else — a local
//! `--serve`, signed out, a site without the library — the probe fails and
//! the composer shows no button.

import { send, subscribe } from "../hooks/useIPC";

export type PromptVariable = { name: string; default: string };
export type LibraryPrompt = {
  id: string;
  title: string;
  description: string | null;
  category: string | null;
  body: string;
  variables: PromptVariable[];
  visibility: "private" | "course" | "org";
  course: string | null;
  owner: string | null;
  mine: boolean;
  uses: number;
  my_uses: number;
};

const VAR_RE = /\{\{\s*([^{}|\n]{1,60}?)\s*(?:\|([^{}\n]{0,200}))?\}\}/g;

/// Same pattern as the api's `variables()`. A variable left empty takes its
/// default, and with no default stays visible as `{{name}}`.
export function fillPrompt(p: LibraryPrompt, values: Record<string, string>): string {
  const defaults = new Map(p.variables.map((v) => [v.name, v.default]));
  return p.body.replace(
    VAR_RE,
    (whole, name: string) => values[name]?.trim() || defaults.get(name) || whole,
  );
}

const inDesktop = typeof window !== "undefined" && !!window.ipc;
let seq = 0;

function viaEngine(method: string, path: string): Promise<unknown> {
  const req_id = `prompt-${++seq}`;
  return new Promise((resolve, reject) => {
    const timer = window.setTimeout(() => {
      off();
      reject(new Error("timeout"));
    }, 20_000);
    const off = subscribe((m) => {
      if (m.type !== "room_api_result" || m.req_id !== req_id) return;
      window.clearTimeout(timer);
      off();
      const status = m.status as number;
      if (m.error || status < 200 || status >= 300) reject(new Error(String(m.error ?? status)));
      else resolve(m.body);
    });
    send({ type: "room_api", req_id, method, path, body: null });
  });
}

async function viaCookie(method: string, path: string): Promise<unknown> {
  const r = await fetch(path, { method, credentials: "same-origin" });
  if (!r.ok) throw new Error(String(r.status));
  if (r.status === 204) return null;
  return r.json();
}

const call = inDesktop ? viaEngine : viaCookie;

export async function loadPrompts(): Promise<LibraryPrompt[]> {
  const list = await call("GET", "/api/prompts");
  if (!Array.isArray(list)) throw new Error("no prompt library");
  return list as LibraryPrompt[];
}

let probe: Promise<boolean> | null = null;

/// Asked once per page load; the composer mounts more than once.
export function libraryAvailable(): Promise<boolean> {
  probe ??= loadPrompts().then(
    () => true,
    () => false,
  );
  return probe;
}

export function countUse(id: string): void {
  call("POST", `/api/prompts/${id}/use`).catch(() => {});
}
