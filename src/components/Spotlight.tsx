// The universal search bar (separate frameless window, Ctrl/Cmd+Shift+Space).
// Type to search files, folders and apps; Enter opens, Ctrl/Cmd+Enter shows
// in folder, Alt+Enter opens a PDF in DeskFolio (when installed), Esc or
// clicking elsewhere hides it.

import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useCallback, useEffect, useRef, useState } from "react";
import logo from "../assets/logo.png";
import { api, errorText } from "../lib/api";
import { parentDir } from "../lib/format";
import type { SearchEntry } from "../lib/types";
import { isMac } from "../shell/menu";
import { AppGridIcon, FileIcon, FolderIcon } from "./Icons";

/** C:\Users\me\Documents → ~\Documents (and /Users/me, /home/me). */
function shortPath(p: string): string {
  return p.replace(/^[A-Za-z]:\\Users\\[^\\]+(?=\\|$)/, "~").replace(/^\/(Users|home)\/[^/]+(?=\/|$)/, "~");
}

const isPdf = (h: SearchEntry | undefined) => h?.kind === "file" && /\.pdf$/i.test(h.name);

const KIND_LABEL: Record<SearchEntry["kind"], string> = { app: "Application", folder: "Folder", file: "File" };

// System icons by path, kept for the whole session (the backend caches too).
const iconCache = new Map<string, string>();

const win = getCurrentWindow();

export function Spotlight() {
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<SearchEntry[]>([]);
  const [sel, setSel] = useState(0);
  const [error, setError] = useState("");
  // DeskFolio installed here: PDFs get an "Open in DeskFolio" action.
  const [folio, setFolio] = useState(false);
  const [, setIconTick] = useState(0);
  const input = useRef<HTMLInputElement>(null);
  /** The words the results on screen belong to. */
  const [answered, setAnswered] = useState("");
  /** Enter pressed before the results were in: open the first one then. */
  const early = useRef<{ reveal: boolean; folio: boolean } | null>(null);
  const selectedRow = useRef<HTMLDivElement>(null);

  const hide = useCallback(() => {
    void win.hide();
  }, []);

  useEffect(() => {
    selectedRow.current?.scrollIntoView({ block: "nearest" });
  }, [sel, hits]);

  // Focus and select on every show; hide when focus leaves.
  useEffect(() => {
    const checkFolio = () =>
      api
        .desklabTools()
        .then((t) => setFolio(t.some((x) => x.id === "deskfolio" && x.installed)))
        .catch(() => setFolio(false));
    // Same Light/Dark choice as the main window ("system" = the media query decides).
    const applyTheme = () =>
      api
        .getConfig()
        .then((c) => {
          if (c.settings.theme === "system") document.documentElement.removeAttribute("data-theme");
          else document.documentElement.setAttribute("data-theme", c.settings.theme);
        })
        .catch(() => document.documentElement.removeAttribute("data-theme"));
    void checkFolio();
    void applyTheme();
    const unShown = listen("spotlight-shown", () => {
      void checkFolio();
      void applyTheme();
      setError("");
      input.current?.focus();
      input.current?.select();
    });
    const unFocus = win.onFocusChanged(({ payload: focused }) => {
      if (!focused) void win.hide();
    });
    input.current?.focus();
    return () => {
      void unShown.then((f) => f());
      void unFocus.then((f) => f());
    };
  }, []);

  useEffect(() => {
    let live = true;
    early.current = null;
    if (!query.trim()) {
      setHits([]);
      setError("");
      setAnswered("");
      return;
    }
    api
      .universalSearch(query)
      .then((h) => {
        if (!live) return;
        setHits(h);
        setSel(0);
        setError("");
        setAnswered(query);
        const go = early.current;
        early.current = null;
        if (go) void open(h[0], go.reveal, go.folio && isPdf(h[0]));
        const missing = h.filter((x) => !iconCache.has(x.path)).map((x): [string, string] => [x.path, x.kind]);
        if (missing.length === 0) return;
        api
          .searchIcons(missing)
          .then((icons) => {
            for (const [p, url] of Object.entries(icons)) iconCache.set(p, url);
            if (live) setIconTick((t) => t + 1);
          })
          // No icon is fine: the generic one stays.
          .catch(() => undefined);
      })
      .catch((e) => {
        if (!live) return;
        setHits([]);
        setError(errorText(e));
      });
    return () => {
      live = false;
    };
  }, [query]);

  async function open(hit: SearchEntry | undefined, reveal: boolean, inFolio = false) {
    if (!hit) return;
    try {
      if (inFolio) await api.openTool("deskfolio", hit.path);
      else if (reveal) await api.revealFile(hit.path);
      else await api.launch(hit.path);
      hide();
    } catch (e) {
      setError(errorText(e));
    }
  }

  function onKey(e: React.KeyboardEvent) {
    if (e.key === "Escape") {
      e.preventDefault();
      if (query) setQuery("");
      else hide();
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      setSel((s) => Math.min(s + 1, Math.max(hits.length - 1, 0)));
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setSel((s) => Math.max(s - 1, 0));
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (query.trim() && answered !== query) {
        early.current = { reveal: e.ctrlKey || e.metaKey, folio: e.altKey && folio };
        return;
      }
      const hit = hits[sel];
      void open(hit, e.ctrlKey || e.metaKey, e.altKey && folio && isPdf(hit));
    }
  }

  return (
    <div className="spotlight" onKeyDown={onKey}>
      <div className="spot-bar">
        <img src={logo} alt="" className="spot-logo" />
        <input
          ref={input}
          className="spot-input"
          value={query}
          placeholder="Search files, folders and apps…"
          spellCheck={false}
          autoComplete="off"
          aria-label="Search files, folders and apps"
          role="combobox"
          aria-expanded={hits.length > 0}
          aria-controls="spot-results"
          aria-activedescendant={hits[sel] ? `spot-${sel}` : undefined}
          onChange={(e) => setQuery(e.target.value)}
        />
        <kbd className="spot-kbd">esc</kbd>
      </div>
      {(hits.length > 0 || error || (query.trim() && answered === query)) && (
        <div className="spot-results" id="spot-results" role="listbox" aria-label="Results">
          {error && <div className="spot-empty error-text">{error}</div>}
          {!error && hits.length === 0 && answered === query && <div className="spot-empty">No matches for “{query.trim()}”</div>}
          {hits.map((h, i) => (
            <div
              key={h.path}
              ref={i === sel ? selectedRow : undefined}
              id={`spot-${i}`}
              role="option"
              aria-selected={i === sel}
              className={i === sel ? "spot-row selected" : "spot-row"}
              // Not on enter: a list scrolled by the keys would follow a resting pointer.
              onMouseMove={() => i !== sel && setSel(i)}
              onClick={(e) => void open(h, e.ctrlKey || e.metaKey)}
            >
              {iconCache.has(h.path) ? (
                <span className="spot-icon native">
                  <img src={iconCache.get(h.path)} alt="" width={28} height={28} />
                </span>
              ) : (
                <span className={`spot-icon ${h.kind}`}>
                  {h.kind === "app" ? <AppGridIcon size={18} /> : h.kind === "folder" ? <FolderIcon size={18} /> : <FileIcon size={18} />}
                </span>
              )}
              <span className="spot-text">
                <span className="spot-name">{h.name}</span>
                <span className="spot-path">{h.kind === "app" ? KIND_LABEL.app : shortPath(parentDir(h.path))}</span>
              </span>
              {i === sel && folio && isPdf(h) && (
                <button
                  className="spot-action"
                  title={isMac ? "⌥Enter" : "Alt+Enter"}
                  onClick={(e) => {
                    e.stopPropagation();
                    void open(h, false, true);
                  }}
                >
                  Open in DeskFolio
                </button>
              )}
              {i === sel && <span className="spot-hint">{h.kind === "app" ? "Open" : `Open  ·  ${isMac ? "⌘" : "Ctrl+"}Enter show`}</span>}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
