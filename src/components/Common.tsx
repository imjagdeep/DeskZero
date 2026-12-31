import { open } from "@tauri-apps/plugin-dialog";
import { useEffect, useRef } from "react";
import { api } from "../lib/api";
import { dismissToast, toastError, useToasts } from "../lib/store";

/** Keyboard behaviour every sheet shares: Esc closes it, Tab stays inside,
 *  and something in it has the focus from the start. Put the ref on it. */
export function useSheet(onClose: () => void) {
  const ref = useRef<HTMLDivElement>(null);
  const close = useRef(onClose);
  close.current = onClose;
  useEffect(() => {
    const inside = () =>
      [...(ref.current?.querySelectorAll<HTMLElement>("button, input, select, textarea") ?? [])].filter((el) => !el.matches(":disabled"));
    if (!ref.current?.contains(document.activeElement)) inside()[0]?.focus();
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        close.current();
      } else if (e.key === "Tab") {
        const all = inside();
        const at = all.indexOf(document.activeElement as HTMLElement);
        const leaving = e.shiftKey ? at <= 0 : at < 0 || at === all.length - 1;
        if (!all.length || !leaving) return;
        e.preventDefault();
        all[e.shiftKey ? all.length - 1 : 0].focus();
      }
    };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, []);
  return ref;
}

/** Native folder picker; resolves to null when cancelled. */
export async function pickFolder(title: string): Promise<string | null> {
  try {
    const r = await open({ directory: true, multiple: false, title });
    return typeof r === "string" ? r : null;
  } catch (e) {
    toastError(e);
    return null;
  }
}

export function FolderField({
  label,
  value,
  onChange,
}: {
  label: string;
  value: string;
  onChange: (path: string) => void;
}) {
  return (
    <div className="folder-field">
      <span className="folder-label">{label}</span>
      <span className="folder-path" title={value}>{value || "No folder chosen"}</span>
      <button
        onClick={async () => {
          const p = await pickFolder(label);
          if (p) onChange(p);
        }}
      >
        Choose…
      </button>
    </div>
  );
}

export function RevealButton({ path }: { path: string }) {
  return (
    <button className="link" title="Show in folder" onClick={() => api.revealFile(path).catch(toastError)}>
      Show
    </button>
  );
}

export function Toasts() {
  const toasts = useToasts();
  return (
    <div className="toasts" aria-live="polite">
      {toasts.map((t) => (
        <div key={t.id} className={t.error ? "toast error" : "toast"}>
          <span>{t.text}</span>
          {t.action && (
            <button
              className="toast-action"
              onClick={() => {
                dismissToast(t.id);
                t.action?.run();
              }}
            >
              {t.action.label}
            </button>
          )}
          <button className="toast-close" aria-label="Dismiss" onClick={() => dismissToast(t.id)}>
            ×
          </button>
        </div>
      ))}
    </div>
  );
}

export function PageHeader({ title, children }: { title: string; children?: React.ReactNode }) {
  return (
    <header className="page-header">
      <h1>{title}</h1>
      <div className="page-actions">{children}</div>
    </header>
  );
}

/** A friendlier empty state: icon, short title, one line of help. */
export function EmptyState({
  icon,
  title,
  children,
}: {
  icon: React.ReactNode;
  title: string;
  children?: React.ReactNode;
}) {
  return (
    <div className="empty empty-big">
      <span className="empty-icon">{icon}</span>
      <div className="empty-title">{title}</div>
      {children && <div>{children}</div>}
    </div>
  );
}
