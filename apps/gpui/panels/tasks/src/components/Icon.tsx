import type { CSSProperties } from "react";
import adjust from "@/assets/superhero/adjust.svg?raw";
import agent from "@/assets/superhero/agent.svg?raw";
import branch from "@/assets/superhero/branch.svg?raw";
import check from "@/assets/superhero/check.svg?raw";
import checklist from "@/assets/superhero/checklist.svg?raw";
import chevronLeft from "@/assets/superhero/chevron-left.svg?raw";
import chevronRight from "@/assets/superhero/chevron-right.svg?raw";
import circle from "@/assets/superhero/circle.svg?raw";
import circleDashed from "@/assets/superhero/circle-dashed.svg?raw";
import close from "@/assets/superhero/close.svg?raw";
import errorCircle from "@/assets/superhero/error-circle.svg?raw";
import fileDiff from "@/assets/superhero/file-diff.svg?raw";
import lock from "@/assets/superhero/lock.svg?raw";
import merge from "@/assets/superhero/merge.svg?raw";
import pullRequest from "@/assets/superhero/pull-request.svg?raw";
import pullRequestClosed from "@/assets/superhero/pull-request-closed.svg?raw";
import question from "@/assets/superhero/question.svg?raw";
import refresh from "@/assets/superhero/refresh.svg?raw";
import search from "@/assets/superhero/search.svg?raw";
import server from "@/assets/superhero/server.svg?raw";
import spinner from "@/assets/superhero/spinner.svg?raw";
import trendDown from "@/assets/superhero/trend-down.svg?raw";
import trendUp from "@/assets/superhero/trend-up.svg?raw";
import unplug from "@/assets/superhero/unplug.svg?raw";
import usage from "@/assets/superhero/usage.svg?raw";
import antigravityPng from "@/assets/brand/antigravity.png";
import claudeMark from "@/assets/brand/claude.svg?raw";
import grokMark from "@/assets/brand/grok.svg?raw";
import openaiMark from "@/assets/brand/openai.svg?raw";
import { providerBrand } from "@/lib/detail";

// The superheroicons 16/solid glyphs the native Tasks panel drew (`superhero/<name>.svg`),
// bundled so the panel needs no host assets. They paint in `currentColor`.
const ICONS = {
  adjust,
  agent,
  branch,
  check,
  checklist,
  "chevron-left": chevronLeft,
  "chevron-right": chevronRight,
  circle,
  "circle-dashed": circleDashed,
  close,
  "error-circle": errorCircle,
  "file-diff": fileDiff,
  lock,
  merge,
  "pull-request": pullRequest,
  "pull-request-closed": pullRequestClosed,
  question,
  refresh,
  search,
  server,
  spinner,
  "trend-down": trendDown,
  "trend-up": trendUp,
  unplug,
  usage,
} as const;

export type IconName = keyof typeof ICONS;

export function Icon({
  name,
  size = 16,
  className,
  style,
}: {
  name: IconName;
  size?: number;
  className?: string;
  style?: CSSProperties;
}) {
  return (
    <span
      aria-hidden
      className={`inline-flex shrink-0 items-center justify-center [&>svg]:size-full ${className ?? ""}`}
      style={{ width: size, height: size, ...style }}
      // Trusted, bundled SVG markup.
      dangerouslySetInnerHTML={{ __html: ICONS[name] }}
    />
  );
}

/**
 * The brand mark Conn shows for an agent's provider: the Claude starburst in Claude orange, the
 * Antigravity mark, the OpenAI knot or Grok mark in `color`, else the generic agent glyph.
 */
export function ProviderMark({ provider, size, color }: { provider: string | null | undefined; size: number; color: string }) {
  const brand = providerBrand(provider);
  if (brand === "antigravity") {
    return <img src={antigravityPng} alt="" aria-hidden width={size} height={size} className="shrink-0 object-contain" />;
  }
  const markup = brand === "claude" ? claudeMark : brand === "openai" ? openaiMark : brand === "grok" ? grokMark : null;
  if (!markup) return <Icon name="agent" size={size} style={{ color }} />;
  return (
    <span
      aria-hidden
      className="inline-flex shrink-0 [&>svg]:size-full"
      style={{ width: size, height: size, color: brand === "claude" ? "var(--tasks-claude)" : color }}
      dangerouslySetInnerHTML={{ __html: markup }}
    />
  );
}
