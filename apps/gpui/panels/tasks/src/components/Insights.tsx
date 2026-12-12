// The board's 2-row insights strip and the expandable per-metric chart (native
// `panels/tasks/insights.rs`, `TasksInsights.tsx`).

import {
  INSIGHTS,
  type InsightResult,
  type InsightSpec,
  formatInsightValue,
  insightByProvider,
  insightChangeText,
  insightChangeTone,
  insightChangeTrend,
  insightGridLayout,
  insightHint,
  insightResult,
  insightTrend,
  periodScope,
  sparklineHeight,
  stripHeight,
} from "@/lib/insights";
import { DASH } from "@/lib/format";
import type { InsightId, InsightsPeriod, TaskInsights } from "@/types";
import { AXIS_TOP_OVERHANG_PX, Sparkline, TrendChart } from "./Charts";
import { IconButton, Tooltip } from "./chrome";
import { Icon } from "./Icon";

/** Minimum width of each insight card: all four columns fit a standard right panel. */
const CARD_MIN_WIDTH_PX = 130;
/** Top padding of an insight card and of the open chart's box. */
const CARD_PAD_TOP_PX = 10;
/** Flex gap between the rows inside an insight card and the open chart's box. */
const CARD_GAP_PX = 4;
/** Extra room between the open chart's number row and its top y label. */
const CHART_EXTRA_TOP_GAP_PX = 8;
/** Space above the chart, on top of the box's flex gap. */
const CHART_TOP_GAP_PX = CARD_PAD_TOP_PX - CARD_GAP_PX + AXIS_TOP_OVERHANG_PX + CHART_EXTRA_TOP_GAP_PX;

function ChangeIndicator({ spec, result }: { spec: InsightSpec; result: InsightResult }) {
  const text = insightChangeText(spec, result);
  if (text === null) return null;
  const tone = insightChangeTone(spec, result.change);
  const color =
    tone === "good"
      ? "var(--success-foreground)"
      : tone === "bad"
        ? "var(--destructive-foreground)"
        : result.change === null
          ? "color-mix(in srgb, var(--muted-foreground) 70%, transparent)"
          : "var(--muted-foreground)";
  const down = insightChangeTrend(result.change);
  return (
    <span className="flex shrink-0 items-center gap-1 text-ui tabular-nums" style={{ color }}>
      {down !== null ? <Icon name={down ? "trend-down" : "trend-up"} size={14} /> : null}
      {text}
    </span>
  );
}

function InsightCard({
  spec,
  insights,
  scope,
  span,
  height,
  rowDivider,
  columnDivider,
  onOpen,
}: {
  spec: InsightSpec;
  insights: TaskInsights | null;
  scope: string;
  span: number;
  height: number;
  rowDivider: boolean;
  columnDivider: boolean;
  onOpen: () => void;
}) {
  const result = insightResult(insights, spec.id);
  const formatted = result.value !== null ? formatInsightValue(spec.id, result.value) : null;
  const trend = insightTrend(insights, spec.id) ?? [];
  return (
    <Tooltip text={`${insightHint(spec.id, insights)} ${scope}`}>
      <button
        type="button"
        aria-label={`${spec.label}: ${formatted ?? "no data"}`}
        onClick={onOpen}
        className={`flex cursor-pointer flex-col px-3 pt-[10px] pb-2 text-left hover:bg-shell-highlight ${
          rowDivider ? "border-t" : ""
        } ${columnDivider ? "border-l" : ""}`}
        style={{
          height,
          minWidth: span * CARD_MIN_WIDTH_PX,
          flex: `${span} 1 0px`,
          gap: CARD_GAP_PX,
        }}
      >
        <span className="truncate text-sm text-muted-foreground">{spec.label}</span>
        <span className="flex min-w-0 items-baseline gap-2">
          <span
            className="shrink-0 text-[18px] leading-6 font-medium tabular-nums"
            style={{
              color: formatted !== null ? "var(--foreground)" : "color-mix(in srgb, var(--muted-foreground) 60%, transparent)",
            }}
          >
            {formatted ?? DASH}
          </span>
          <ChangeIndicator spec={spec} result={result} />
        </span>
        <Sparkline points={trend} height={sparklineHeight(height)} />
      </button>
    </Tooltip>
  );
}

function InsightDetail({
  spec,
  insights,
  onClose,
}: {
  spec: InsightSpec;
  insights: TaskInsights | null;
  onClose: () => void;
}) {
  const result = insightResult(insights, spec.id);
  const formatted = result.value !== null ? formatInsightValue(spec.id, result.value) : DASH;
  const trend = insightTrend(insights, spec.id);
  const legend = insightByProvider(insights, spec.id)
    .map((entry) => `${entry.provider} ${entry.value !== null ? formatInsightValue(spec.id, entry.value) : DASH}`)
    .join(" · ");
  return (
    <div
      role="region"
      aria-label={`${spec.label} chart`}
      className="relative flex size-full flex-col px-3 pt-[10px] pb-2"
      style={{ gap: CARD_GAP_PX }}
    >
      <div className="absolute top-1 right-1">
        <IconButton icon="close" label={`Close ${spec.label} chart`} onClick={onClose} />
      </div>
      <div className="h-5 shrink-0 truncate pr-8 text-sm text-muted-foreground">{spec.label}</div>
      <div className="flex h-6 min-w-0 shrink-0 items-baseline gap-2 whitespace-nowrap">
        <span className="shrink-0 text-[18px] leading-6 font-medium text-foreground tabular-nums">{formatted}</span>
        <ChangeIndicator spec={spec} result={result} />
        <span className="ml-auto min-w-0 truncate text-ui text-muted-foreground">{legend}</span>
      </div>
      <div className="min-h-0 flex-1" style={{ marginTop: CHART_TOP_GAP_PX }}>
        {trend && trend.length > 0 ? (
          <TrendChart insightId={spec.id} points={trend} />
        ) : (
          <div className="flex size-full items-center justify-center text-ui text-muted-foreground">
            Orbit reports no history for this number yet.
          </div>
        )}
      </div>
    </div>
  );
}

/** The insights strip, or nothing when every insight is hidden in settings. */
export function InsightsStrip({
  insights,
  period,
  searching,
  hidden,
  expanded,
  onExpand,
}: {
  insights: TaskInsights | null;
  period: InsightsPeriod;
  searching: boolean;
  hidden: readonly InsightId[];
  expanded: InsightId | null;
  onExpand: (id: InsightId | null) => void;
}) {
  const shown = INSIGHTS.filter((spec) => !hidden.includes(spec.id));
  if (shown.length === 0) return null;
  const grid = insightGridLayout(shown.length);
  const height = stripHeight(grid.rows);
  const openSpec = expanded ? shown.find((spec) => spec.id === expanded) ?? null : null;
  const scope = periodScope(period, searching);
  const cardHeight = height / grid.rows;

  return (
    // The bottom rule is in both views, so opening a chart cannot move the lanes.
    <section
      aria-label="Task insights"
      className="w-full shrink-0 overflow-hidden border-b border-shell-divider"
      style={{ height: height + 1 }}
    >
      {openSpec ? (
        <InsightDetail spec={openSpec} insights={insights} onClose={() => onExpand(null)} />
      ) : (
        <div className="size-full overflow-x-auto overflow-y-hidden">
          <div className="flex w-full flex-col" style={{ minWidth: grid.columns * CARD_MIN_WIDTH_PX }}>
            {Array.from({ length: grid.rows }, (_, rowIdx) => {
              const start = rowIdx * grid.columns;
              const row = shown.slice(start, start + grid.columns);
              return (
                <div key={rowIdx} className="flex w-full items-stretch">
                  {row.map((spec, offset) => {
                    const index = start + offset;
                    return (
                      <InsightCard
                        key={spec.id}
                        spec={spec}
                        insights={insights}
                        scope={scope}
                        span={index + 1 === shown.length ? grid.lastSpan : 1}
                        height={cardHeight}
                        rowDivider={rowIdx > 0}
                        columnDivider={offset > 0}
                        onOpen={() => onExpand(spec.id)}
                      />
                    );
                  })}
                </div>
              );
            })}
          </div>
        </div>
      )}
    </section>
  );
}
