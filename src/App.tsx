import React, { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
import {
  AntigravityIcon,
  ClaudeIcon,
  CloseIcon,
  GearIcon,
  GrokIcon,
  OpenAIIcon,
  OpenCodeIcon,
} from "./icons";

// Must match .info-panel / grid values in style.css
const CARD_MIN_WIDTH = 380;
const GRID_GAP = 14;
const PANEL_PADDING = 16;
const MAX_COLS = 3;
// Small slack so DPI rounding can't push the grid below the column threshold
// or clip the bottom settings button.
const WIDTH_SLACK = 4;
const HEIGHT_SLACK = 4;

/** Window inner width needed to show `cols` columns at CARD_MIN_WIDTH each. */
function widthForCols(cols: number): number {
  return cols * CARD_MIN_WIDTH + (cols - 1) * GRID_GAP + PANEL_PADDING * 2 + WIDTH_SLACK;
}

/** How many columns fit in a given window inner width (used on manual resize). */
function colsForWidth(width: number): number {
  const fit = Math.floor((width - PANEL_PADDING * 2 + GRID_GAP) / (CARD_MIN_WIDTH + GRID_GAP));
  return Math.max(1, Math.min(MAX_COLS, fit));
}

/** Preferred column count for a given number of cards (roughly square). */
function colsForCards(count: number): number {
  return Math.min(MAX_COLS, Math.ceil(Math.sqrt(Math.max(1, count))));
}

interface UsageWindow {
  label: string;
  percent: number;
  resets_at: string | null;
}

type ServiceResult =
  | { status: "ok"; windows: UsageWindow[] }
  | { status: "not_logged_in"; login_hint: string }
  | { status: "not_installed" }
  | { status: "error"; message: string };

interface AllUsage {
  claude: ServiceResult;
  codex: ServiceResult;
  opencode: ServiceResult;
  grok: ServiceResult;
  antigravity: ServiceResult;
}

type ProviderId = keyof AllUsage;

interface Settings {
  providers: Record<ProviderId, boolean>;
}

const DEFAULT_SETTINGS: Settings = {
  providers: {
    claude: true,
    codex: true,
    opencode: true,
    grok: true,
    antigravity: true,
  },
};

const PROVIDERS: { id: ProviderId; name: string; icon: () => ReactNode }[] = [
  { id: "claude", name: "Claude Code", icon: () => <ClaudeIcon /> },
  { id: "codex", name: "Codex CLI", icon: () => <OpenAIIcon /> },
  { id: "opencode", name: "OpenCode Go", icon: () => <OpenCodeIcon /> },
  { id: "grok", name: "Grok", icon: () => <GrokIcon /> },
  { id: "antigravity", name: "Antigravity", icon: () => <AntigravityIcon /> },
];

function formatCountdown(iso: string): string {
  const diffMs = new Date(iso).getTime() - Date.now();
  if (diffMs <= 0) return "now";
  const mins = Math.floor(diffMs / 60_000);
  const hrs = Math.floor(mins / 60);
  const remainMins = mins % 60;
  const days = Math.floor(hrs / 24);
  const remainHrs = hrs % 24;
  if (days > 0) return `${days}d ${remainHrs}h`;
  if (hrs > 0) return `${hrs}h ${remainMins}m`;
  return `${mins}m`;
}

function formatDateTime(iso: string): string {
  const d = new Date(iso);
  return d.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
}

function Bar({ percent }: { percent: number }) {
  const clamped = Math.min(100, Math.max(0, percent));
  const color = clamped > 80 ? "#ef4444" : clamped > 50 ? "#eab308" : "#22c55e";

  return (
    <div className="bar">
      <div
        className="bar-fill"
        style={{ width: `${clamped}%`, background: color }}
      />
    </div>
  );
}

const HOUR_MS = 3_600_000;
const DAY_MS = 24 * HOUR_MS;

// One dot per unit of the window (7 days, 5 hours); filled = units remaining.
const WINDOW_DOTS: { prefix: string; count: number; unitMs: number; unit: string }[] = [
  { prefix: "Weekly", count: 7, unitMs: DAY_MS, unit: "day" },
  { prefix: "5h", count: 5, unitMs: HOUR_MS, unit: "hour" },
];

function WindowDots({
  resetsAt,
  count,
  unitMs,
  unit,
}: {
  resetsAt: string;
  count: number;
  unitMs: number;
  unit: string;
}) {
  const diffMs = new Date(resetsAt).getTime() - Date.now();
  const remaining = Math.min(count, Math.max(0, diffMs / unitMs));
  return (
    <span className="day-dots" title={`${remaining.toFixed(1)} of ${count} ${unit}s left`}>
      {Array.from({ length: count }, (_, i) => {
        // Dot i covers units [i, i+1); fill it by however much of that unit remains.
        const fill = Math.min(1, Math.max(0, remaining - i));
        return (
          <span
            key={i}
            className="day-dot"
            style={{ "--fill": `${Math.round(fill * 100)}%` } as React.CSSProperties}
          />
        );
      })}
    </span>
  );
}

function Metric({ window }: { window: UsageWindow }) {
  const dots = WINDOW_DOTS.find((d) => window.label.startsWith(d.prefix));
  return (
    <div className="metric">
      <div className="metric-label">
        <span>{window.label}</span>
        <span>{Math.round(window.percent)}% used</span>
      </div>
      <Bar percent={window.percent} />
      {window.resets_at && (
        <div className="resets">
          <span className="resets-left">
            <span>Resets in {formatCountdown(window.resets_at)}</span>
            {dots && <WindowDots resetsAt={window.resets_at} {...dots} />}
          </span>
          <span>{formatDateTime(window.resets_at)}</span>
        </div>
      )}
    </div>
  );
}

function Service({
  name,
  icon,
  result,
}: {
  name: string;
  icon: ReactNode;
  result: ServiceResult;
}) {
  return (
    <div className="service">
      <div className="service-header">
        {icon}
        <span>{name}</span>
      </div>
      {result.status === "ok" ? (
        result.windows.map((w) => <Metric key={w.label} window={w} />)
      ) : result.status === "not_logged_in" ? (
        <div className="hint">{result.login_hint}</div>
      ) : result.status === "error" ? (
        <div className="hint">{result.message}</div>
      ) : null}
    </div>
  );
}

const NO_PROVIDERS_HINT =
  "No supported CLI found. Install and log in to Claude Code, Codex CLI, OpenCode, Grok or Antigravity.";
const ALL_DISABLED_HINT =
  "All providers are disabled. Click the gear icon to enable them.";

function visibleServices(usage: AllUsage, settings: Settings) {
  return PROVIDERS.filter((p) => settings.providers[p.id])
    .map((p) => ({
      id: p.id,
      name: p.name,
      icon: p.icon(),
      result: usage[p.id],
    }))
    .filter((s) => s.result.status !== "not_installed");
}

function SettingsScreen({
  settings,
  onToggle,
  onClose,
}: {
  settings: Settings;
  onToggle: (id: ProviderId) => void;
  onClose: () => void;
}) {
  return (
    <>
      <div className="settings-header">
        <span>Settings</span>
        <button
          type="button"
          className="icon-btn"
          onClick={onClose}
          aria-label="Close settings"
          title="Close"
        >
          <CloseIcon className="action-icon" />
        </button>
      </div>
      <div className="settings-list">
        {PROVIDERS.map((p) => {
          const enabled = settings.providers[p.id];
          return (
            <div key={p.id} className="settings-row">
              <div className="settings-provider">
                {p.icon()}
                <span>{p.name}</span>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={enabled}
                aria-label={p.name}
                className={`toggle${enabled ? " on" : ""}`}
                onClick={() => onToggle(p.id)}
              >
                <span className="toggle-thumb" />
              </button>
            </div>
          );
        })}
      </div>
    </>
  );
}

export function App() {
  const [usage, setUsage] = useState<AllUsage | null>(null);
  const [settings, setSettings] = useState<Settings>(DEFAULT_SETTINGS);
  const [showSettings, setShowSettings] = useState(false);
  const [cols, setCols] = useState(() => colsForWidth(globalThis.innerWidth));
  const panelRef = useRef<HTMLDivElement>(null);
  const sizedFor = useRef<string>("");

  const fetchUsage = useCallback(() => {
    invoke<AllUsage>("get_usage").then(setUsage).catch(() => {});
  }, []);

  // Manual window resizes re-derive the column count from the real width.
  useEffect(() => {
    const onResize = () => setCols(colsForWidth(globalThis.innerWidth));
    globalThis.addEventListener("resize", onResize);
    return () => globalThis.removeEventListener("resize", onResize);
  }, []);

  // Allow pressing Escape to leave the settings screen.
  useEffect(() => {
    if (!showSettings) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setShowSettings(false);
    };
    globalThis.addEventListener("keydown", onKeyDown);
    return () => globalThis.removeEventListener("keydown", onKeyDown);
  }, [showSettings]);

  // Size the window to fit the usage cards + bottom settings button whenever
  // their shape changes (first load, toggling providers, or logging in/out).
  // Opening the settings screen never resizes the window.
  useLayoutEffect(() => {
    const panel = panelRef.current;
    if (showSettings || !usage || !panel) return;

    const visible = visibleServices(usage, settings);
    const signature = visible
      .map((s) => `${s.id}:${s.result.status === "ok" ? s.result.windows.length : s.result.status}`)
      .join(",");

    if (signature === sizedFor.current) return;
    sizedFor.current = signature;

    const targetCols = colsForCards(visible.length);
    const width = widthForCols(targetCols);

    // Lay the panel out exactly as it will appear after the resize (explicit
    // column count + target width) and measure the resulting height including
    // the settings footer. Nothing here depends on the current viewport, so
    // scrollbars/DPI can't skew it. (.info-panel is border-box; macOS pins
    // min-height to the viewport.)
    panel.style.setProperty("--cols", String(targetCols));
    panel.style.width = `${width}px`;
    panel.style.height = "auto";
    panel.style.minHeight = "0";
    const height =
      Math.ceil(Math.max(panel.getBoundingClientRect().height, panel.scrollHeight)) + HEIGHT_SLACK;
    panel.style.width = "";
    panel.style.height = "";
    panel.style.minHeight = "";

    setCols(targetCols);
    getCurrentWindow()
      .setSize(new LogicalSize(width, height))
      .catch((e) => console.error("setSize failed", e));
  }, [usage, settings, showSettings]);

  useEffect(() => {
    invoke<Settings>("get_settings")
      .then((loaded) =>
        setSettings({
          providers: { ...DEFAULT_SETTINGS.providers, ...loaded.providers },
        })
      )
      .catch(() => {})
      .finally(fetchUsage);

    const id = setInterval(fetchUsage, 60_000);
    return () => clearInterval(id);
  }, [fetchUsage]);

  const handleToggleProvider = (id: ProviderId) => {
    const nextEnabled = !settings.providers[id];
    const next: Settings = {
      providers: { ...settings.providers, [id]: nextEnabled },
    };
    setSettings(next);
    invoke("save_settings", { settings: next })
      .then(() => {
        if (nextEnabled) fetchUsage();
      })
      .catch((e) => console.error("save_settings failed", e));
  };

  if (showSettings) {
    return (
      <div className="info-panel settings-panel" ref={panelRef}>
        <SettingsScreen
          settings={settings}
          onToggle={handleToggleProvider}
          onClose={() => setShowSettings(false)}
        />
      </div>
    );
  }

  if (!usage) {
    return (
      <div className="info-panel">
        <div className="hint">Loading...</div>
        <div className="panel-footer">
          <button
            type="button"
            className="icon-btn"
            onClick={() => setShowSettings(true)}
            aria-label="Settings"
            title="Settings"
          >
            <GearIcon className="action-icon" />
          </button>
        </div>
      </div>
    );
  }

  const services = visibleServices(usage, settings);
  const anyEnabled = PROVIDERS.some((p) => settings.providers[p.id]);

  return (
    <div
      className="info-panel"
      ref={panelRef}
      style={{ "--cols": String(cols) } as React.CSSProperties}
    >
      {services.length === 0 ? (
        <div className="hint">
          {anyEnabled ? NO_PROVIDERS_HINT : ALL_DISABLED_HINT}
        </div>
      ) : (
        services.map((s) => (
          <Service key={s.id} name={s.name} icon={s.icon} result={s.result} />
        ))
      )}
      <div className="panel-footer">
        <button
          type="button"
          className="icon-btn"
          onClick={() => setShowSettings(true)}
          aria-label="Settings"
          title="Settings"
        >
          <GearIcon className="action-icon" />
        </button>
      </div>
    </div>
  );
}
