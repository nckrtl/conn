// Sparklines and the expanded trend chart (native `panels/tasks/charts.rs`, `InsightCharts.tsx`).

import { useId, useLayoutEffect, useRef, useState } from "react";
import { formatChartDateLabel } from "@/lib/format";
import {
  SPARKLINE_BASE_HEIGHT_PX,
  type TrendPoint,
  formatInsightValue,
  hoverIndexFromX,
  niceScale,
  sparklinePoints,
  xAxisIndices,
} from "@/lib/insights";
import type { InsightId } from "@/types";

/** Opacity of the card sparkline's line. */
const SPARKLINE_STROKE_OPACITY = 0.7;
/** Conn's `<Fade opacity={0.22}>`: the top of the area gradient under the line, in both charts. */
const SERIES_AREA_OPACITY = 0.22;

const AXIS_LABEL_WIDTH_PX = 40;
export const CHART_MARGIN_LEFT_PX = 44;
const CHART_MARGIN_TOP_PX = 6;
const CHART_MARGIN_RIGHT_PX = 4;
const CHART_MARGIN_BOTTOM_PX = 24;
const AXIS_LINE_HEIGHT_PX = 14;
/** How far the first y label's text box starts above the chart's top edge. */
export const AXIS_TOP_OVERHANG_PX = AXIS_LINE_HEIGHT_PX / 2 - CHART_MARGIN_TOP_PX;

export function useElementSize<T extends HTMLElement>() {
  const ref = useRef<T | null>(null);
  const [size, setSize] = useState({ width: 0, height: 0 });
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const measure = () => {
      const rect = el.getBoundingClientRect();
      setSize((prev) =>
        prev.width === rect.width && prev.height === rect.height ? prev : { width: rect.width, height: rect.height },
      );
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);
  return [ref, size] as const;
}

function polyline(points: Array<[number, number]>): string {
  return points.map(([x, y]) => `${x.toFixed(2)},${y.toFixed(2)}`).join(" ");
}

function areaPath(points: Array<[number, number]>, baseline: number): string {
  if (points.length === 0) return "";
  const [first] = points;
  const last = points[points.length - 1]!;
  return `M${polyline(points).replace(/ /g, " L")} L${last[0].toFixed(2)},${baseline} L${first![0].toFixed(2)},${baseline} Z`;
}

/** A `height`px sparkline: a soft muted area fade under a 1.5px muted line. */
export function Sparkline({ points, height }: { points: readonly TrendPoint[]; height: number }) {
  const [ref, size] = useElementSize<HTMLDivElement>();
  const gradientId = useId();
  const placed = size.width > 2 && height > 2 ? sparklinePoints(points, size.width) : [];
  const scaleY = height / SPARKLINE_BASE_HEIGHT_PX;
  const scaled = placed.map(([x, y]) => [x, y * scaleY] as [number, number]);
  return (
    <div ref={ref} className="mt-auto w-full shrink-0" style={{ height }} aria-hidden>
      {scaled.length >= 2 ? (
        <svg width={size.width} height={height} className="block overflow-visible">
          <defs>
            <linearGradient id={gradientId} x1="0" x2="0" y1="0" y2="1">
              <stop offset="0%" stopColor="var(--muted-foreground)" stopOpacity={SERIES_AREA_OPACITY} />
              <stop offset="100%" stopColor="var(--muted-foreground)" stopOpacity={0} />
            </linearGradient>
          </defs>
          <path d={areaPath(scaled, height)} fill={`url(#${gradientId})`} />
          <polyline
            points={polyline(scaled)}
            fill="none"
            stroke="var(--muted-foreground)"
            strokeOpacity={SPARKLINE_STROKE_OPACITY}
            strokeWidth={1.5}
            strokeLinejoin="round"
            strokeLinecap="round"
          />
        </svg>
      ) : null}
    </div>
  );
}

/**
 * The expanded full-width trend chart: dashed gridlines on a nice scale, y labels on the left
 * edge, first/middle/last date labels, a hover crosshair, the active point and a tooltip card.
 */
export function TrendChart({ insightId, points }: { insightId: InsightId; points: readonly TrendPoint[] }) {
  const [ref, size] = useElementSize<HTMLDivElement>();
  const [hover, setHover] = useState<number | null>(null);
  const gradientId = useId();
  const count = points.length;
  const values = points.map((p) => p.value);
  const scale = niceScale(count ? Math.min(...values) : 0, count ? Math.max(...values) : 1);
  const span = Math.max(scale.high - scale.low, Number.EPSILON);
  const { width, height } = size;
  const plotW = Math.max(width - CHART_MARGIN_LEFT_PX - CHART_MARGIN_RIGHT_PX, 1);
  const plotH = Math.max(height - CHART_MARGIN_TOP_PX - CHART_MARGIN_BOTTOM_PX, 1);
  const drawable = width > CHART_MARGIN_LEFT_PX + 8 && height > 40;
  const yOf = (value: number) => CHART_MARGIN_TOP_PX + plotH - ((value - scale.low) / span) * plotH;
  const xOf = (index: number) =>
    count <= 1 ? CHART_MARGIN_LEFT_PX : CHART_MARGIN_LEFT_PX + (index / (count - 1)) * plotW;
  const placed = points.map((p, i) => [xOf(i), yOf(p.value)] as [number, number]);
  const baseline = CHART_MARGIN_TOP_PX + plotH;
  const active = hover !== null && hover < count ? hover : null;
  const activePoint = active !== null ? points[active]! : null;

  let tooltipStyle: React.CSSProperties | null = null;
  if (active !== null) {
    const xPos = xOf(active);
    tooltipStyle =
      xPos > width * 0.5
        ? { right: Math.max(width - xPos + 10, 4) }
        : { left: Math.min(xPos + 10, Math.max(width - 150, 4)) };
  }

  return (
    <div
      ref={ref}
      role="group"
      aria-label="Insight trend chart"
      className="relative size-full min-h-0"
      onMouseMove={(event) => {
        const rect = event.currentTarget.getBoundingClientRect();
        const next = hoverIndexFromX(event.clientX - rect.left, CHART_MARGIN_LEFT_PX, plotW, count);
        setHover((prev) => (prev === next ? prev : next));
      }}
      onMouseLeave={() => setHover(null)}
    >
      {drawable ? (
        <svg width={width} height={height} className="absolute inset-0 block" aria-hidden>
          <defs>
            <linearGradient id={gradientId} x1="0" x2="0" y1="0" y2="1">
              <stop offset="0%" stopColor="var(--muted-foreground)" stopOpacity={SERIES_AREA_OPACITY} />
              <stop offset="100%" stopColor="var(--muted-foreground)" stopOpacity={0} />
            </linearGradient>
          </defs>
          {scale.ticks.map((tick) => (
            <line
              key={tick}
              x1={CHART_MARGIN_LEFT_PX}
              x2={CHART_MARGIN_LEFT_PX + plotW}
              y1={yOf(tick)}
              y2={yOf(tick)}
              stroke="var(--tasks-chart-grid)"
              strokeWidth={1}
              strokeDasharray="3 3"
            />
          ))}
          {active !== null ? (
            <line
              x1={xOf(active)}
              x2={xOf(active)}
              y1={CHART_MARGIN_TOP_PX}
              y2={baseline}
              stroke="color-mix(in srgb, var(--muted-foreground) 50%, transparent)"
              strokeWidth={1}
            />
          ) : null}
          {count >= 2 ? (
            <>
              <path d={areaPath(placed, baseline)} fill={`url(#${gradientId})`} />
              <polyline
                points={polyline(placed)}
                fill="none"
                stroke="var(--foreground)"
                strokeWidth={2}
                strokeLinejoin="round"
                strokeLinecap="round"
              />
            </>
          ) : null}
          {activePoint && active !== null ? (
            <circle
              cx={xOf(active)}
              cy={yOf(activePoint.value)}
              r={4.5}
              fill="var(--foreground)"
              stroke="var(--background)"
              strokeWidth={2}
            />
          ) : null}
        </svg>
      ) : null}

      {/* Y-axis tick labels, each starting on the chart's left edge, centred on its gridline. */}
      <div
        className="pointer-events-none absolute left-0"
        style={{ top: CHART_MARGIN_TOP_PX, bottom: CHART_MARGIN_BOTTOM_PX, width: AXIS_LABEL_WIDTH_PX }}
      >
        {scale.ticks.map((tick) => (
          <div
            key={tick}
            className="absolute right-0 left-0 flex justify-start text-[11px] leading-[14px] whitespace-nowrap text-muted-foreground"
            style={{ top: `${(1 - (tick - scale.low) / span) * 100}%`, marginTop: -AXIS_LINE_HEIGHT_PX / 2 }}
          >
            <span>{formatInsightValue(insightId, tick)}</span>
          </div>
        ))}
      </div>

      {/* X-axis date labels: first, middle, last. */}
      <div
        className="pointer-events-none absolute flex h-4 items-center justify-between text-[11px] leading-[14px] text-muted-foreground"
        style={{ left: CHART_MARGIN_LEFT_PX, right: CHART_MARGIN_RIGHT_PX, bottom: 2 }}
      >
        {xAxisIndices(count).map((index) => (
          <span key={index}>{formatChartDateLabel(points[index]!.date)}</span>
        ))}
      </div>

      {activePoint && tooltipStyle ? (
        <div
          role="status"
          className="pointer-events-none absolute top-1 min-w-[144px] rounded-lg border border-shell-divider bg-popover px-2.5 py-2 text-ui text-popover-foreground shadow-[0_6px_16px_-4px_rgb(0_0_0/0.22)]"
          style={tooltipStyle}
        >
          <div className="mb-1 text-muted-foreground">{formatChartDateLabel(activePoint.date)}</div>
          <div className="flex items-center gap-2">
            <span className="size-2 shrink-0 rounded-full bg-foreground" />
            <span className="flex-1 text-foreground">All providers</span>
            <span className="text-foreground tabular-nums">{formatInsightValue(insightId, activePoint.value)}</span>
          </div>
          <div className="mt-1 flex items-center gap-2 border-t border-tasks-popover-rule pt-1">
            <span className="w-2 shrink-0" />
            <span className="flex-1 font-medium text-foreground">Total</span>
            <span className="font-medium text-foreground tabular-nums">
              {formatInsightValue(insightId, activePoint.value)}
            </span>
          </div>
        </div>
      ) : null}
    </div>
  );
}
