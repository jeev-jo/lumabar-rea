/**
 * Quick tiles: power, VPN, batteries of connected devices, a sound recorder,
 * UV and air quality, break reminders, and Home Assistant.
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { KeyForm, ServiceIcon } from "./ai";
import { Ring, usePoll } from "./gadgets";
import { useBattery } from "./pc";
import { updateConfig, useTick, useWidgetData, type WidgetProps } from "./shared";
import { PlacePicker, type WeatherConfig } from "./weather";

const G = {
  power: "\uE7E8",
  lock: "\uE72E",
  sleep: "\uE708",
  signout: "\uF3B1",
  restart: "\uE777",
  vpn: "\uE705",
  laptop: "\uE7F8",
  bluetooth: "\uE702",
  mic: "\uE720",
  stop: "\uE71A",
  sun: "\uE706",
  water: "\uEB42",
  stand: "\uE805",
  eyes: "\uE7B3",
  check: "\uE73E",
  home: "\uE80F",
  bulb: "\uEA80",
  plug: "\uE945",
  scene: "\uE790",
};
const stop = (e: React.SyntheticEvent) => e.stopPropagation();

// ---- Power ----------------------------------------------------------------------

const POWER = [
  { id: "lock", label: "Lock", glyph: G.lock, sure: false },
  { id: "sleep", label: "Sleep", glyph: G.sleep, sure: false },
  { id: "signout", label: "Sign out", glyph: G.signout, sure: true },
  { id: "restart", label: "Restart", glyph: G.restart, sure: true },
  { id: "shutdown", label: "Shut down", glyph: G.power, sure: true },
];

export function PowerTile({ instance, preview }: WidgetProps) {
  return (
    <div className={`w-quick ${instance.size}`} title="Lock, sleep, restart or shut down">
      {/* The dock only offers the harmless one directly; the rest are in the details. */}
      {instance.size === "m" && (
        <button
          className="round"
          title="Lock this PC"
          aria-label="Lock this PC"
          onClick={(e) => {
            stop(e);
            if (!preview) invoke("power_action", { action: "lock" });
          }}
        >
          <span className="glyph">{G.lock}</span>
        </button>
      )}
      <span className="glyph big">{G.power}</span>
      {instance.size === "m" && <span>Power</span>}
    </div>
  );
}

export function PowerPanel() {
  const [sure, setSure] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    if (!sure) return;
    const t = setTimeout(() => setSure(null), 4000);
    return () => clearTimeout(t);
  }, [sure]);
  return (
    <div className="panel">
      <h3>Power</h3>
      <div className="power-grid">
        {POWER.map((p) => (
          <button
            key={p.id}
            className={sure === p.id ? "sure" : ""}
            onClick={() => {
              if (p.sure && sure !== p.id) return setSure(p.id);
              setSure(null);
              setError(null);
              invoke("power_action", { action: p.id }).catch((e) => setError(String(e)));
            }}
          >
            <span className="glyph">{p.glyph}</span>
            {sure === p.id ? "Click again" : p.label}
          </button>
        ))}
      </div>
      {error && <p className="error">{error}</p>}
      <p className="fine">Signing out, restarting and shutting down need a second click. Apps with unsaved work can still stop it.</p>
    </div>
  );
}

// ---- VPN --------------------------------------------------------------------------

type Profile = { name: string; server: string; connected: boolean };

export function VpnTile({ instance, preview }: WidgetProps) {
  const [up] = usePoll<string[]>("vpn_active", 5000, ["Work"], preview);
  const on = !!up?.length;
  return (
    <div className={`w-quick ${instance.size}${on ? " on" : ""}`} title={on ? `VPN on: ${up!.join(", ")}` : "No VPN connected"}>
      <span className="glyph big">{G.vpn}</span>
      {instance.size !== "s" && (
        <span className="two">
          <b>{on ? up![0] : "VPN"}</b>
          <small>{up === null ? "…" : on ? "Connected" : "Not connected"}</small>
        </span>
      )}
    </div>
  );
}

export function VpnPanel() {
  const [up, , reload] = usePoll<string[]>("vpn_active", 4000, []);
  const [list, setList] = useState<Profile[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(() => invoke<Profile[]>("vpn_profiles").then(setList).catch((e) => setError(String(e))), []);
  useEffect(() => {
    load();
  }, [load]);
  // Apps such as WireGuard or Tailscale aren't in Windows' list; they're shown, but switched in their own app.
  const others = (up ?? []).filter((n) => !list?.some((p) => p.name === n));
  return (
    <div className="panel">
      <h3>VPN</h3>
      {list === null && !error && <p className="fine">Looking…</p>}
      <ul className="rows">
        {list?.map((p) => (
          <li key={p.name}>
            <span className={`state${p.connected ? " on" : ""}`} />
            <span className="grow">
              <b>{p.name}</b>
              <small>{p.server}</small>
            </span>
            <button
              className={p.connected ? "" : "primary"}
              disabled={busy !== null}
              onClick={() => {
                setBusy(p.name);
                setError(null);
                invoke("vpn_set", { name: p.name, connect: !p.connected })
                  .catch((e) => setError(String(e)))
                  .then(() => Promise.all([load(), reload()]))
                  .then(() => setBusy(null));
              }}
            >
              {busy === p.name ? "Working…" : p.connected ? "Disconnect" : "Connect"}
            </button>
          </li>
        ))}
        {others.map((n) => (
          <li key={n}>
            <span className="state on" />
            <span className="grow">
              <b>{n}</b>
              <small>Connected by its own app</small>
            </span>
          </li>
        ))}
      </ul>
      {list?.length === 0 && !others.length && <p className="fine">No VPN is set up in Windows.</p>}
      {error && <p className="error">{error}</p>}
      <button className="link" onClick={() => invoke("open_windows_settings", { page: "network-vpn" })}>
        Windows VPN settings
      </button>
    </div>
  );
}

// ---- Batteries of connected devices ---------------------------------------------------

type Device = { name: string; percent: number; connected: boolean };
const DEMO_DEVICES: Device[] = [
  { name: "Headphones", percent: 80, connected: true },
  { name: "Mouse", percent: 35, connected: true },
];

function useDevices(preview?: boolean) {
  const [found] = usePoll<Device[]>("device_batteries", 60_000, DEMO_DEVICES, preview);
  const pc = useBattery(preview);
  const devices = found?.filter((d) => d.connected) ?? [];
  const all = pc ? [{ name: "This PC", percent: pc.percent, connected: true }, ...devices] : devices;
  return { all, away: found?.filter((d) => !d.connected) ?? [], ready: found !== null };
}

export function DevicesTile({ instance, preview }: WidgetProps) {
  const { all, ready } = useDevices(preview);
  const shown = all.slice(0, { s: 1, m: 2, l: 4 }[instance.size]);
  if (!shown.length) return <div className="w-quick">{ready ? "No batteries" : "…"}</div>;
  return (
    <div className={`w-quick devices ${instance.size}`} title={all.map((d) => `${d.name}: ${d.percent}%`).join("\n")}>
      {shown.map((d) => (
        <span key={d.name} className={`dev${d.percent <= 20 ? " low" : ""}`}>
          <Ring percent={d.percent} size={30} of="charge" />
          <i>{d.percent}</i>
        </span>
      ))}
      {instance.size !== "s" && shown.length === 1 && (
        <span className="two">
          <b>{shown[0].name}</b>
          <small>{shown[0].percent}%</small>
        </span>
      )}
    </div>
  );
}

export function DevicesPanel() {
  const { all, away, ready } = useDevices();
  return (
    <div className="panel">
      <h3>Batteries</h3>
      <ul className="rows">
        {[...all, ...away].map((d) => (
          <li key={d.name} className={d.connected ? "" : "dim"}>
            <span className="glyph">{d.name === "This PC" ? G.laptop : G.bluetooth}</span>
            <span className="grow">
              <b>{d.name}</b>
              <span className={`meter ${d.percent <= 20 ? "critical" : "ok"}`}>
                <i style={{ width: `${d.percent}%` }} />
              </span>
            </span>
            <b>{d.percent}%</b>
          </li>
        ))}
      </ul>
      {ready && !all.length && !away.length && <p className="fine">Nothing here reports a battery level.</p>}
      <p className="fine">Bluetooth devices appear when they tell Windows their charge; not all do. Faded ones aren't connected, and show their last level.</p>
      <button className="link" onClick={() => invoke("open_windows_settings", { page: "bluetooth" })}>
        Bluetooth settings
      </button>
    </div>
  );
}

// ---- Recorder ----------------------------------------------------------------------------

const mmss = (ms: number) => {
  const s = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(s / 3600);
  return `${h ? `${h}:` : ""}${String(Math.floor((s % 3600) / 60)).padStart(h ? 2 : 1, "0")}:${String(s % 60).padStart(2, "0")}`;
};

function useRecorder(preview?: boolean) {
  const [state, , reload] = usePoll<{ started: number | null }>("recorder_state", 2000, { started: null }, preview);
  const now = useTick(state?.started ? 500 : 5000);
  const [note, setNote] = useState<{ text: string; bad?: boolean } | null>(null);
  const [busy, setBusy] = useState(false);
  const on = !!state?.started;
  const toggle = async () => {
    if (preview || busy) return;
    setBusy(true);
    setNote(null);
    try {
      if (on) setNote({ text: `Saved ${await invoke<string>("recorder_stop")}` });
      else await invoke("recorder_start");
    } catch (e) {
      setNote({ text: String(e), bad: true });
    }
    setBusy(false);
    reload();
  };
  return { on, elapsed: on ? now - state!.started! : 0, toggle, note, busy };
}

export function RecorderTile({ instance, preview }: WidgetProps) {
  const r = useRecorder(preview);
  return (
    <div className={`w-quick ${instance.size}${r.on ? " recording" : ""}`} title={r.note?.text ?? (r.on ? "Recording. Click the square to stop and save." : "Record the microphone")}>
      <button
        className="round rec"
        aria-label={r.on ? "Stop and save" : "Start recording"}
        onClick={(e) => {
          stop(e);
          r.toggle();
        }}
      >
        <span className="glyph">{r.on ? G.stop : G.mic}</span>
      </button>
      {instance.size === "m" && (r.on ? <b>{mmss(r.elapsed)}</b> : <span>{r.note?.bad ? "Can't record" : r.note ? "Saved" : "Record"}</span>)}
    </div>
  );
}

export function RecorderPanel() {
  const r = useRecorder();
  return (
    <div className="panel">
      <h3>Recorder</h3>
      <div className="big-time">{mmss(r.elapsed)}</div>
      <div className="row-buttons">
        <button className="primary" disabled={r.busy} onClick={r.toggle}>
          {r.on ? "Stop and save" : "Record"}
        </button>
        <button onClick={() => invoke("recorder_folder")}>Open folder</button>
      </div>
      {r.note && <p className={r.note.bad ? "error" : "fine"}>{r.note.text}</p>}
      <p className="fine">Records the default microphone to Documents\Sound Recordings, on this PC only.</p>
      <button className="link" onClick={() => invoke("open_windows_settings", { page: "privacy-microphone" })}>
        Microphone privacy settings
      </button>
    </div>
  );
}

// ---- UV and air quality --------------------------------------------------------------------

type Air = { uv: number; uv_max: number; aqi: number; pm25: number; pm10: number; ozone: number; uv_hours: number[] };
const DEMO_AIR: Air = { uv: 5.2, uv_max: 7, aqi: 42, pm25: 9, pm10: 18, ozone: 60, uv_hours: Array.from({ length: 24 }, (_, i) => Math.max(0, 7 - Math.abs(12.5 - i) * 1.3)) };

// The WHO's UV bands and the US EPA's air quality bands.
const uvBand = (v: number): [string, string] => (v < 3 ? ["Low", "ok"] : v < 6 ? ["Moderate", "warning"] : v < 8 ? ["High", "warning"] : v < 11 ? ["Very high", "critical"] : ["Extreme", "critical"]);
const aqiBand = (v: number): [string, string] =>
  v <= 50 ? ["Good", "ok"] : v <= 100 ? ["Moderate", "warning"] : v <= 150 ? ["Unhealthy for some", "warning"] : v <= 200 ? ["Unhealthy", "critical"] : v <= 300 ? ["Very unhealthy", "critical"] : ["Hazardous", "critical"];

function useAir(cfg: WeatherConfig, preview?: boolean) {
  const [air, setAir] = useState<Air | null>(preview ? DEMO_AIR : null);
  const [error, setError] = useState<string | null>(null);
  const lat = cfg.place?.latitude;
  const lon = cfg.place?.longitude;
  useEffect(() => {
    if (preview || lat === undefined || lon === undefined) return;
    let live = true;
    const load = () =>
      invoke<Air>("air_quality", { latitude: lat, longitude: lon })
        .then((a) => live && (setAir(a), setError(null)))
        .catch((e) => live && setError(String(e)));
    load();
    const id = setInterval(load, 20 * 60_000);
    return () => {
      live = false;
      clearInterval(id);
    };
  }, [lat, lon, preview]);
  return { air, error };
}

export function AirTile({ instance, preview }: WidgetProps<WeatherConfig>) {
  const { air, error } = useAir(instance.config, preview);
  if (!preview && !instance.config.place) return <div className="w-quick">Set city</div>;
  if (!air) return <div className="w-quick">{error ? "Offline" : "…"}</div>;
  const [uvText, uvLevel] = uvBand(air.uv);
  const [aqText, aqLevel] = aqiBand(air.aqi);
  return (
    <div className={`w-quick air ${instance.size}`} title={`UV ${air.uv.toFixed(1)} (${uvText}), up to ${air.uv_max.toFixed(0)} today\nAir quality ${Math.round(air.aqi)} (${aqText})`}>
      <span className={`fact ${uvLevel}`}>
        <small>UV</small>
        <b>{Math.round(air.uv)}</b>
        {instance.size === "l" && <em>{uvText}</em>}
      </span>
      {instance.size !== "s" && (
        <span className={`fact ${aqLevel}`}>
          <small>Air</small>
          <b>{Math.round(air.aqi)}</b>
          {instance.size === "l" && <em>{aqText}</em>}
        </span>
      )}
    </div>
  );
}

export function AirPanel({ instance }: WidgetProps<WeatherConfig>) {
  const { air, error } = useAir(instance.config);
  const [editing, setEditing] = useState(false);
  const place = instance.config.place;
  if (editing || !place) {
    return (
      <div className="panel" onClick={(e) => (e.target as HTMLElement).closest("li button") && setEditing(false)}>
        <h3>UV and air</h3>
        <PlacePicker id={instance.id} cfg={instance.config} />
      </div>
    );
  }
  const hour = new Date().getHours();
  return (
    <div className="panel">
      <h3>
        UV and air <span className="now">{place.name}</span>
      </h3>
      {error && <p className="error">{error}</p>}
      {air && (
        <>
          <div className="air-pair">
            <div className={uvBand(air.uv)[1]}>
              <small>UV index</small>
              <b>{air.uv.toFixed(1)}</b>
              <span>{uvBand(air.uv)[0]}</span>
            </div>
            <div className={aqiBand(air.aqi)[1]}>
              <small>Air quality (US)</small>
              <b>{Math.round(air.aqi)}</b>
              <span>{aqiBand(air.aqi)[0]}</span>
            </div>
          </div>
          <div className="uv-bars" aria-label="UV index by hour">
            {air.uv_hours.map((v, i) => (
              <i key={i} className={`${uvBand(v)[1]}${i === hour ? " now" : ""}`} style={{ height: `${Math.max(3, (v / Math.max(8, air.uv_max)) * 100)}%` }} title={`${i}:00: ${v.toFixed(1)}`} />
            ))}
          </div>
          <div className="reading">
            <div className="line">
              <span>Highest UV today</span>
              <b>{air.uv_max.toFixed(1)}</b>
            </div>
            <div className="line">
              <span>Fine dust (PM2.5)</span>
              <b>{air.pm25.toFixed(0)} µg/m³</b>
            </div>
            <div className="line">
              <span>Dust (PM10)</span>
              <b>{air.pm10.toFixed(0)} µg/m³</b>
            </div>
            <div className="line">
              <span>Ozone</span>
              <b>{air.ozone.toFixed(0)} µg/m³</b>
            </div>
          </div>
        </>
      )}
      <button className="link" onClick={() => setEditing(true)}>
        Change city
      </button>
      <p className="fine">From Open-Meteo. Only the city's position is sent.</p>
    </div>
  );
}

// ---- Break reminders ---------------------------------------------------------------------------

const HABITS = [
  { id: "eyes", label: "Rest your eyes", hint: "Look at something far away for 20 seconds", glyph: G.eyes, every: 20 },
  { id: "stand", label: "Stand up", hint: "Stretch or walk a little", glyph: G.stand, every: 50 },
  { id: "water", label: "Drink water", hint: "A few sips", glyph: G.water, every: 60 },
] as const;
type HabitId = (typeof HABITS)[number]["id"];
/** Minutes between reminders; 0 turns one off. */
type BreaksConfig = Partial<Record<HabitId, number>> & { quiet?: boolean };
type BreaksData = { since: Partial<Record<HabitId, number>>; day: string; done: Partial<Record<HabitId, number>> };

const dayKey = () => new Date().toDateString();

function useBreaks(id: string, cfg: BreaksConfig, preview?: boolean) {
  const now = useTick(preview ? 60_000 : 10_000);
  const [data, save, loaded] = useWidgetData<BreaksData | null>(id, null, preview);
  const d = data ?? { since: {}, day: dayKey(), done: {} };
  const list = HABITS.map((h) => {
    const every = cfg[h.id] ?? h.every;
    const since = d.since[h.id] ?? now;
    return { ...h, every, due: since + every * 60_000, count: d.day === dayKey() ? (d.done[h.id] ?? 0) : 0 };
  }).filter((h) => h.every > 0);
  const next = [...list].sort((a, b) => a.due - b.due)[0];
  const did = (h: HabitId) => {
    const today = d.day === dayKey() ? d.done : {};
    save({ since: { ...d.since, [h]: Date.now() }, day: dayKey(), done: { ...today, [h]: (today[h] ?? 0) + 1 } });
  };
  const restart = () => save({ ...d, since: Object.fromEntries(HABITS.map((h) => [h.id, Date.now()])) });
  return { now, data, loaded, list, next, did, restart };
}

export function BreaksTile({ instance, preview }: WidgetProps<BreaksConfig>) {
  const cfg = instance.config;
  const { now, data, loaded, next, did, restart } = useBreaks(instance.id, cfg, preview);
  const last = useRef(now);
  const rung = useRef("");
  // The countdown starts when the widget is added, and again after the PC slept:
  // time away from the screen was already a break.
  useEffect(() => {
    if (preview || !loaded) return;
    if (!data || now - last.current > 10 * 60_000) restart();
    last.current = now;
  }, [now, loaded, preview]);
  const due = !!next && now >= next.due;
  useEffect(() => {
    const key = next ? `${next.id}${next.due}` : "";
    if (preview || !due || rung.current === key) return;
    rung.current = key;
    if (!cfg.quiet) invoke("play_alert");
  }, [due, next?.id, next?.due, preview]);
  if (!next) return <div className="w-quick">Breaks off</div>;
  const mins = preview ? 12 : Math.max(0, Math.ceil((next.due - now) / 60_000));
  return (
    <div className={`w-quick ${instance.size}${due ? " due" : ""}`} title={due ? next.hint : `${next.label} in ${mins} min`}>
      {due ? (
        <button
          className="round"
          title="Done"
          aria-label={`${next.label}: done`}
          onClick={(e) => {
            stop(e);
            did(next.id);
          }}
        >
          <span className="glyph">{G.check}</span>
        </button>
      ) : (
        <span className="glyph big">{next.glyph}</span>
      )}
      {instance.size === "s" ? (
        !due && <b>{mins}m</b>
      ) : (
        <span className="two">
          <b>{next.label}</b>
          <small>{due ? "Now" : `in ${mins} min`}</small>
        </span>
      )}
    </div>
  );
}

export function BreaksPanel({ instance }: WidgetProps<BreaksConfig>) {
  const cfg = instance.config;
  const { now, list, did, restart } = useBreaks(instance.id, cfg);
  const set = (patch: BreaksConfig) => updateConfig(instance.id, { ...cfg, ...patch });
  return (
    <div className="panel">
      <h3>Breaks</h3>
      <ul className="rows">
        {HABITS.map((h) => {
          const live = list.find((x) => x.id === h.id);
          const mins = live ? Math.ceil((live.due - now) / 60_000) : 0;
          return (
            <li key={h.id} className={live ? "" : "dim"}>
              <span className="glyph">{h.glyph}</span>
              <span className="grow">
                <b>{h.label}</b>
                <small>{!live ? "Off" : `${mins <= 0 ? "Now" : `in ${mins} min`} · ${live.count} today`}</small>
              </span>
              <select aria-label={`${h.label}: how often`} value={cfg[h.id] ?? h.every} onChange={(e) => set({ [h.id]: Number(e.target.value) })}>
                <option value={0}>Off</option>
                {[15, 20, 30, 45, 50, 60, 90, 120].map((m) => (
                  <option key={m} value={m}>
                    {m} min
                  </option>
                ))}
              </select>
              <button disabled={!live} onClick={() => did(h.id)}>
                Done
              </button>
            </li>
          );
        })}
      </ul>
      <label className="tick">
        <input type="checkbox" checked={!cfg.quiet} onChange={(e) => set({ quiet: !e.target.checked })} /> Play a chime
      </label>
      <button className="link" onClick={restart}>
        Start the countdowns again
      </button>
      <p className="fine">Countdowns start over after the PC has been asleep.</p>
    </div>
  );
}

// ---- Home Assistant ----------------------------------------------------------------------------------

type Entity = { id: string; name: string; kind: string; on: boolean; available: boolean };
type HomeConfig = { url?: string; pick?: string };
const DEMO_HOME: Entity[] = [
  { id: "light.desk", name: "Desk lamp", kind: "light", on: true, available: true },
  { id: "light.hall", name: "Hall", kind: "light", on: true, available: true },
];
const homeGlyph = (k: string) => (k === "light" ? G.bulb : k === "scene" ? G.scene : G.plug);

function useHome(id: string, cfg: HomeConfig, preview?: boolean) {
  const [list, setList] = useState<Entity[] | null>(preview ? DEMO_HOME : null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(() => {
    if (preview) return;
    invoke<Entity[]>("home_states", { id })
      .then((l) => (setList(l), setError(null)))
      .catch((e) => setError(String(e)));
  }, [id, cfg.url, preview]);
  useEffect(() => {
    load();
    const t = setInterval(load, 15_000);
    return () => clearInterval(t);
  }, [load]);
  const press = (e: Entity) => {
    if (preview) return;
    if (e.kind !== "scene") setList((l) => l?.map((x) => (x.id === e.id ? { ...x, on: !x.on } : x)) ?? l);
    invoke("home_toggle", { id, entity: e.id })
      .catch((err) => setError(String(err)))
      .then(() => setTimeout(load, 700));
  };
  return { list, error, load, press };
}

export function HomeTile({ instance, preview }: WidgetProps<HomeConfig>) {
  const cfg = instance.config;
  const { list, error, press } = useHome(instance.id, cfg, preview);
  const lit = list?.filter((e) => e.kind === "light" && e.on).length ?? 0;
  const pick = list?.find((e) => e.id === cfg.pick);
  if (!list) return <div className="w-quick" title={error ?? ""}>{error?.startsWith("Add ") ? "Set up" : error ? "Offline" : "…"}</div>;
  if (pick) {
    return (
      <div className={`w-quick ${instance.size}${pick.on ? " on" : ""}`} title={pick.name}>
        <button
          className="round"
          aria-label={`${pick.name}: ${pick.on ? "on" : "off"}`}
          disabled={!pick.available}
          onClick={(e) => {
            stop(e);
            press(pick);
          }}
        >
          <span className="glyph">{homeGlyph(pick.kind)}</span>
        </button>
        {instance.size !== "s" && (
          <span className="two">
            <b>{pick.name}</b>
            <small>{!pick.available ? "Unavailable" : pick.kind === "scene" ? "Scene" : pick.on ? "On" : "Off"}</small>
          </span>
        )}
      </div>
    );
  }
  return (
    <div className={`w-quick ${instance.size}${lit ? " on" : ""}`} title={`${lit} light${lit === 1 ? "" : "s"} on`}>
      <span className="glyph big">{G.home}</span>
      {instance.size === "s" ? (
        <b>{lit}</b>
      ) : (
        <span className="two">
          <b>Home</b>
          <small>{lit ? `${lit} light${lit === 1 ? "" : "s"} on` : "Lights off"}</small>
        </span>
      )}
    </div>
  );
}

export function HomePanel({ instance }: WidgetProps<HomeConfig>) {
  const cfg = instance.config;
  const { list, error, load, press } = useHome(instance.id, cfg);
  const [url, setUrl] = useState(cfg.url ?? "");
  return (
    <div className="panel w-ai-panel">
      <div className="svc-head">
        <ServiceIcon service="homeassistant" label="Home" size={28} />
        <h3>Home Assistant</h3>
      </div>
      <form
        className="svc-fields"
        onSubmit={(e) => {
          e.preventDefault();
          updateConfig(instance.id, { ...cfg, url: url.trim() });
        }}
      >
        <label>
          <span>Address</span>
          <input value={url} spellCheck={false} placeholder="http://homeassistant.local:8123" onChange={(e) => setUrl(e.target.value)} />
        </label>
        {url.trim() !== (cfg.url ?? "") && <button className="primary">Save</button>}
      </form>
      <KeyForm id={instance.id} svc={{ keyHint: "A long-lived access token from Home Assistant → your profile → Security.", keyLabel: "access token" }} onSaved={load} />
      {error && !error.startsWith("Add ") && <p className="error">{error}</p>}
      <ul className="rows">
        {list?.map((e) => (
          <li key={e.id} className={e.available ? "" : "dim"}>
            <span className="glyph">{homeGlyph(e.kind)}</span>
            <span className="grow">
              <b>{e.name}</b>
            </span>
            <button
              className={`star${cfg.pick === e.id ? " on" : ""}`}
              title={cfg.pick === e.id ? "Shown on the dock" : "Show on the dock"}
              onClick={() => updateConfig(instance.id, { ...cfg, pick: cfg.pick === e.id ? undefined : e.id })}
            >
              {cfg.pick === e.id ? "★" : "☆"}
            </button>
            <button className={e.on ? "primary" : ""} disabled={!e.available} onClick={() => press(e)}>
              {e.kind === "scene" ? "Run" : e.on ? "On" : "Off"}
            </button>
          </li>
        ))}
      </ul>
      {list?.length === 0 && <p className="fine">No lights, switches, fans or scenes were found.</p>}
      <p className="fine">★ puts one on the dock, to switch with a click. The token is only sent to your own address.</p>
    </div>
  );
}
