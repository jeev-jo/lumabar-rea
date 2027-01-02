import { useApps } from "./apps";
import { type Settings, updateSettings } from "./settings";

/** In a fixed space icons shrink to make room for more apps, down to this. */
const SMALLEST = 0.66;
/** The narrowest and widest space (settings.rs clamps to the same). */
const MIN = 4;
const MAX = 24;
export const DEFAULT_SLOTS = 10;

/** The app area's width in full-size icons, and how much the icons shrink in it. */
export function appRoom(count: number, slots: number) {
  if (!slots) return null;
  // Still too many at the smallest size: widen the space, so every app stays visible.
  const wide = Math.max(slots, Math.ceil(count * SMALLEST));
  return { wide, scale: Math.min(1, wide / Math.max(count, 1)) };
}

/** − 10 apps + | Automatic: how wide the dock's app area is. */
export function AppSpace({ settings }: { settings: Settings }) {
  const count = useApps().length;
  const slots = settings.app_slots ?? DEFAULT_SLOTS;
  const auto = slots === 0;
  // From Automatic, start at the width the apps take up now.
  const now = appRoom(count, auto ? Math.min(MAX, Math.max(MIN, count)) : slots)!.wide;
  const least = Math.max(MIN, appRoom(count, MIN)!.wide);
  const set = (app_slots: number) => updateSettings({ app_slots }).catch(console.error);
  return (
    <div className="segmented app-space" role="group" aria-label="Space for app icons">
      <button
        aria-label="Narrower"
        title={now <= least ? "The icons can't get any smaller with this many apps" : "Narrower"}
        disabled={now <= least}
        onClick={() => set(now - 1)}
      >
        −
      </button>
      <span aria-live="polite">{auto ? "Automatic" : `${now} apps`}</span>
      <button aria-label="Wider" title="Wider" disabled={now >= MAX} onClick={() => set(now + 1)}>
        +
      </button>
      <button aria-pressed={auto} className={auto ? "on" : ""} title="Grow and shrink with the open apps" onClick={() => set(auto ? now : 0)}>
        Auto
      </button>
    </div>
  );
}
