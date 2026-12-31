// Tiny shared stores over Tauri events (no state library).

import { listen } from "@tauri-apps/api/event";
import { useSyncExternalStore } from "react";
import { api, errorText } from "./api";
import type { AppConfig, PlannedOp, Rule, Settings, Status } from "./types";

export function createStore<T>(initial: T) {
  let value = initial;
  const subs = new Set<() => void>();
  return {
    get: () => value,
    set(next: T) {
      value = next;
      subs.forEach((s) => s());
    },
    subscribe(fn: () => void) {
      subs.add(fn);
      return () => subs.delete(fn);
    },
  };
}

const statusStore = createStore<Status | null>(null);
const configStore = createStore<AppConfig | null>(null);
const previewStore = createStore<PlannedOp[] | null>(null);
/** A button inside a message, e.g. Undo. */
export interface ToastAction {
  label: string;
  run: () => void;
}
const toastStore = createStore<{ id: number; text: string; error: boolean; action?: ToastAction }[]>([]);

export function useStatus() {
  return useSyncExternalStore(statusStore.subscribe, statusStore.get);
}

export function useConfig() {
  return useSyncExternalStore(configStore.subscribe, configStore.get);
}

export function useToasts() {
  return useSyncExternalStore(toastStore.subscribe, toastStore.get);
}

/** The one "Organize N files?" sheet, opened from anywhere. */
export function usePreview() {
  return useSyncExternalStore(previewStore.subscribe, previewStore.get);
}
export function openPreview(plan: PlannedOp[]) {
  previewStore.set(plan);
}
export function closePreview() {
  previewStore.set(null);
}

let toastId = 0;
export function toast(text: string, error = false, action?: ToastAction) {
  const id = ++toastId;
  toastStore.set([...toastStore.get(), { id, text, error, action }]);
  setTimeout(() => dismissToast(id), error || action ? 7000 : 3500);
}
export function dismissToast(id: number) {
  toastStore.set(toastStore.get().filter((t) => t.id !== id));
}

export function toastError(e: unknown) {
  toast(errorText(e), true);
}

export async function refreshConfig() {
  try {
    configStore.set(await api.getConfig());
  } catch (e) {
    toastError(e);
  }
}

// Saves run one after another, each on top of what is stored right now, so
// two quick changes (or a change made elsewhere) can't undo each other.
let saving: Promise<unknown> = Promise.resolve();
function inOrder(job: () => Promise<void>): Promise<void> {
  const run = saving.then(job);
  saving = run.catch(() => undefined); // the caller gets the error; the queue goes on
  return run;
}

export function updateSettings(change: (s: Settings) => Partial<Settings>): Promise<void> {
  return inOrder(async () => {
    const { settings } = await api.getConfig();
    await api.saveSettings({ ...settings, ...change(settings) });
    await refreshConfig();
  });
}

export function updateRules(change: (rules: Rule[]) => Rule[]): Promise<void> {
  return inOrder(async () => {
    await api.saveRules(change((await api.getConfig()).rules));
    await refreshConfig();
  });
}

export async function refreshStatus() {
  try {
    statusStore.set(await api.getStatus());
  } catch (e) {
    toastError(e);
  }
}

let started = false;
/** Load initial state and follow backend events. Call once. */
export function startStores() {
  if (started) return;
  started = true;
  void refreshConfig();
  void refreshStatus();
  void listen<Status>("status", (e) => statusStore.set(e.payload));
}
