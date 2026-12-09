import { TrendingDown, TrendingUp, X } from "lucide-react";
import { useMemo, useState } from "react";
import {
  INSIGHTS,
  computeInsightChange,
  formatInsightValue,
  insightSeries,
  rawInsightValue,
} from "@/lib/tasks";
import type { InsightId, TaskInsights } from "@/types";

function Sparkline({ values }: { values: Array<number | null> }) {
  const numeric = values.filter((v): v is number => v !== null);
  if (numeric.length < 2) {
    return <div className="h-5 w-14 opacity-20 border-b border-muted-foreground" />;
  }
  const min = Math.min(...numeric);
  const max = Math.max(...numeric);
  const span = max - min || 1;
  const w = 56;
  const h = 20;
  const pts: string[] = [];
  values.forEach((v, idx) => {
    if (v === null) return;
    const x = values.length > 1 ? (idx / (values.length - 1)) * w : w / 2;
    const y = h - 2 - ((v - min) / span) * (h - 4);
    pts.push(`${x.toFixed(1)},${y.toFixed(1)}`);
  });
  return (
    <svg width={w} height={h} viewBox={`0 0 ${w} ${h}`} className="shrink-0 overflow-visible">
      <polyline
        fill="none"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
        points={pts.join(" ")}
        className="text-primary/80"
      />
    </svg>
  );
}

export function InsightsBar({
  insights,
  hiddenInsights,
  expanded,
  onExpand,
}: {
  insights: TaskInsights | null;
  hiddenInsights: readonly InsightId[];
  expanded: InsightId | null;
  onExpand: (id: InsightId | null) => void;
}) {
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const hiddenSet = useMemo(() => new Set(hiddenInsights), [hiddenInsights]);
  const visible = useMemo(() => INSIGHTS.filter((i) => !hiddenSet.has(i.id)), [hiddenSet]);

  const expandedSpec = expanded ? INSIGHTS.find((i) => i.id === expanded) ?? null : null;
  const expandedSeries = useMemo(
    () => (expanded ? insightSeries(insights, expanded) : []),
    [insights, expanded],
  );

  if (visible.length === 0) return null;

  const numericExpanded = expandedSeries
    .map((p) => p.value)
    .filter((v): v is number => v !== null);
  const expMin = numericExpanded.length > 0 ? Math.min(...numericExpanded) : 0;
  const expMax = numericExpanded.length > 0 ? Math.max(...numericExpanded) : 1;
  const expSpan = expMax - expMin || 1;

  return (
    <div className="border-b border-border px-3 py-2.5 shrink-0">
      <div className="grid grid-cols-2 sm:grid-cols-4 gap-2">
        {visible.map((spec) => {
          const cur = rawInsightValue(insights?.current, spec.id);
          const prev = rawInsightValue(insights?.previous, spec.id);
          const change = computeInsightChange(spec, cur, prev);
          const series = insightSeries(insights, spec.id).map((p) => p.value);
          const isSelected = expanded === spec.id;
          return (
            <button
              key={spec.id}
              type="button"
              onClick={() => {
                setHoverIdx(null);
                onExpand(isSelected ? null : spec.id);
              }}
              className={`flex flex-col gap-1 rounded-lg border px-2.5 py-2 text-left transition-colors ${
                isSelected
                  ? "border-ring bg-accent/50"
                  : "border-border/70 bg-card hover:bg-muted/70"
              }`}
            >
              <div className="flex items-center justify-between gap-1 text-[11px] text-muted-foreground">
                <span className="truncate">{spec.label}</span>
                {change && (
                  <span
                    className={`inline-flex items-center gap-0.5 font-mono text-[10px] shrink-0 ${
                      change.sentiment === "good"
                        ? "text-success"
                        : change.sentiment === "bad"
                          ? "text-destructive"
                          : "text-muted-foreground"
                    }`}
                  >
                    {change.delta > 0 ? (
                      <TrendingUp className="h-2.5 w-2.5" />
                    ) : change.delta < 0 ? (
                      <TrendingDown className="h-2.5 w-2.5" />
                    ) : null}
                    {change.label}
                  </span>
                )}
              </div>
              <div className="flex items-end justify-between gap-2">
                <span className="text-[15px] font-semibold tabular-nums text-foreground">
                  {formatInsightValue(spec.id, cur)}
                </span>
                <Sparkline values={series} />
              </div>
            </button>
          );
        })}
      </div>

      {expandedSpec && (
        <div className="mt-2 rounded-lg border border-border bg-card p-3">
          <div className="flex items-center justify-between gap-2 mb-2">
            <div className="flex items-center gap-2 text-xs">
              <span className="font-medium text-foreground">{expandedSpec.label}</span>
              {hoverIdx !== null && expandedSeries[hoverIdx] ? (
                <span className="font-mono text-muted-foreground">
                  {expandedSeries[hoverIdx]!.label}:{" "}
                  <strong className="text-foreground">
                    {formatInsightValue(expandedSpec.id, expandedSeries[hoverIdx]!.value)}
                  </strong>
                </span>
              ) : (
                <span className="text-muted-foreground">
                  {insights?.period ?? "30d"} trend
                </span>
              )}
            </div>
            <button
              type="button"
              onClick={() => onExpand(null)}
              className="text-muted-foreground hover:text-foreground"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
          {expandedSeries.length > 0 ? (
            <div className="flex h-24 items-end gap-1 pt-2">
              {expandedSeries.map((pt, idx) => {
                const pct =
                  pt.value === null ? 4 : Math.max(8, ((pt.value - expMin) / expSpan) * 100);
                return (
                  <div
                    key={pt.label}
                    onMouseEnter={() => setHoverIdx(idx)}
                    onMouseLeave={() => setHoverIdx(null)}
                    title={`${pt.label}: ${formatInsightValue(expandedSpec.id, pt.value)}`}
                    className="flex-1 flex flex-col justify-end h-full cursor-pointer"
                  >
                    <div
                      style={{ height: `${pct}%` }}
                      className={`w-full rounded-t transition-colors ${
                        pt.value === null
                          ? "bg-muted/40"
                          : hoverIdx === idx
                            ? "bg-primary"
                            : "bg-primary/55"
                      }`}
                    />
                  </div>
                );
              })}
            </div>
          ) : (
            <div className="py-6 text-center text-xs text-muted-foreground">
              No trend buckets reported for this period.
            </div>
          )}
        </div>
      )}
    </div>
  );
}
