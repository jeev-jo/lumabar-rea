import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Edge } from "./settings";
import "./App.css";

/** The popover shows this panel instead of a widget when opened with this id. */
export const TRAY_ID = "tray";

type TrayIcon = {
  id: number;
  name: string;
  tip: string;
  image: string | null;
  /** A one-colour symbol, which could vanish on a background of the same shade. */
  tone: "light" | "dark" | "";
};

const WIDTH = 324;
const PER_ROW = 4;

function heightFor(count: number) {
  const rows = Math.min(5, Math.ceil(count / PER_ROW));
  return count ? 64 + rows * 74 : 130;
}

/** The ^ beside the clock: opens the icons of apps running in the background. */
export function TrayButton({ edge }: { edge: Edge }) {
  async function open(el: HTMLElement) {
    const r = el.getBoundingClientRect();
    const icons = await invoke<TrayIcon[]>("tray_icons").catch(() => []);
    invoke("popover_toggle", {
      id: TRAY_ID,
      anchorX: r.left + r.width / 2,
      width: WIDTH,
      height: heightFor(icons.length),
    }).catch(console.error);
  }
  return (
    <button className="sys tray-button" aria-label="Tray icons" title="Show tray icons" onClick={(e) => open(e.currentTarget)}>
      <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.6" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
        <path d={edge === "top" ? "M5 9l7 7 7-7" : "M5 15l7-7 7 7"} />
      </svg>
    </button>
  );
}

function useTrayIcons() {
  const [icons, setIcons] = useState<TrayIcon[] | null>(null);
  useEffect(() => {
    const load = () => invoke<TrayIcon[]>("tray_icons").then(setIcons).catch(console.error);
    load();
    const changed = listen("tray-changed", load);
    const opened = listen("popover-open", load);
    return () => {
      changed.then((f) => f());
      opened.then((f) => f());
    };
  }, []);
  return icons;
}

/** Show a small icon pixel for pixel, as the taskbar does: stretching it makes it soft. */
function fitImage(img: HTMLImageElement) {
  const size = Math.min(18, img.naturalWidth / window.devicePixelRatio);
  const gap = (22 - size) / 2;
  Object.assign(img.style, { width: `${size}px`, height: `${size}px`, margin: `${gap}px` });
}

export function TrayPanel() {
  const icons = useTrayIcons();
  const [error, setError] = useState("");
  const timer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  if (!icons) return null;

  const click = (id: number, button: "left" | "double" | "middle" | "right") => {
    setError("");
    window.clearTimeout(timer.current);
    invoke("tray_click", { id, button }).catch((e) => {
      setError(String(e));
      timer.current = window.setTimeout(() => setError(""), 5000);
    });
  };
  const paper = getComputedStyle(document.documentElement).colorScheme === "light" ? "light" : "dark";

  return (
    <div className="panel tray-panel">
      <h3>Tray icons</h3>
      {error && (
        <p className="tray-error" role="alert">
          {error}
        </p>
      )}
      {icons.length === 0 && <p className="tray-none">No apps have a tray icon right now. Icons show up here as apps start.</p>}
      <div className="tray-grid">
        {icons.map((i) => (
          <button
            key={i.id}
            className="tray-icon"
            title={i.tip || i.name}
            onClick={(e) => click(i.id, e.detail === 2 ? "double" : "left")}
            onMouseDown={(e) => e.button === 1 && e.preventDefault()}
            onAuxClick={(e) => e.button === 1 && click(i.id, "middle")}
            onContextMenu={(e) => {
              e.preventDefault();
              click(i.id, "right");
            }}
          >
            {i.image ? (
              <img src={i.image} alt="" draggable={false} onLoad={(e) => fitImage(e.currentTarget)} className={i.tone === paper ? "tray-invert" : undefined} />
            ) : (
              <span className="tray-letter">{i.name.slice(0, 1).toUpperCase()}</span>
            )}
            <span className="tray-name">{i.name}</span>
          </button>
        ))}
      </div>
    </div>
  );
}
