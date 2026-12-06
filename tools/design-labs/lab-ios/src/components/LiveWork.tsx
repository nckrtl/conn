import { useEffect, useState } from "react";
import { Icon } from "./Icon";
import { OfflinePill } from "./OfflinePill";
import "./LiveWork.css";

/** One notation for every duration (native `durationText`): "21s", then "3m 24s", then "1h 5m". */
export function durationText(totalSeconds: number) {
  const seconds = Math.max(1, Math.round(totalSeconds));
  if (seconds < 60) return `${seconds}s`;
  if (seconds < 3600) {
    const [m, s] = [Math.floor(seconds / 60), seconds % 60];
    return s === 0 ? `${m}m` : `${m}m ${s}s`;
  }
  const [h, m] = [Math.floor(seconds / 3600), Math.floor((seconds % 3600) / 60)];
  return m === 0 ? `${h}h` : `${h}h ${m}m`;
}

/** Conn mobile's `RunFoldWorking`: plain "Working for 59s", ticking once a second. */
export function WorkingFold({ startSeconds }: { startSeconds: number }) {
  const [seconds, setSeconds] = useState(startSeconds);
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- the label ticks once a second
  useEffect(() => {
    const timer = setInterval(() => setSeconds((value) => value + 1), 1000);
    return () => clearInterval(timer);
  }, []);
  const label = durationText(seconds);
  return (
    <div className="m-working m-working-live" role="status">
      <span className="m-working-label m-working-label-live">Working for {label}</span>
    </div>
  );
}

/** Conn's live row (`ThinkingTimelineRow`): brain icon and a shimmering label, no spinner. */
export function LiveWorkRow({ label }: { label: string }) {
  return (
    <div className="m-live-row" role="status" aria-label={label}>
      <span className="m-live-row-icon">
        <Icon name="thinking" size={16} />
      </span>
      <span className="m-shimmer" data-text={label} aria-hidden>
        {label}
      </span>
    </div>
  );
}

/** What the floating status spot above the composer says; one at a time. */
export type FloatingStatus = "history" | "offline" | "syncing";

/**
 * Native `FeedFloatingControl`: over the end of the feed, one status capsule ("Syncing", "Not
 * connected", or the offline history notice) and the jump-to-latest circle 16 pt beside it. It
 * floats, so it never changes the feed's end gap; a status fades in where it sits.
 */
export function FloatingControl(props: {
  readonly status: FloatingStatus | null;
  readonly showScrollToEnd: boolean;
}) {
  const { status, showScrollToEnd } = props;
  if (!status && !showScrollToEnd) return null;
  return (
    <div className="m-float">
      {status === "offline" && <OfflinePill key="offline" />}
      {status === "syncing" && (
        <div
          key="syncing"
          className="m-float-capsule m-float-status"
          role="status"
          aria-label="Syncing the latest messages"
        >
          <span className="m-float-spinner" aria-hidden />
          <span>Syncing</span>
        </div>
      )}
      {status === "history" && (
        <div key="history" className="m-float-capsule m-float-status" role="status">
          <span>Reconnect to load earlier messages.</span>
        </div>
      )}
      {showScrollToEnd && (
        <button className="m-float-circle" data-morph="materialize" aria-label="Jump to latest">
          <Icon name="chevron-down" size={16} />
        </button>
      )}
    </div>
  );
}
