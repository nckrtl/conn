import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { isSafeExternalUrl, isSafeMarkdownImageUrl } from "@/lib/prLogic";

interface MarkdownBodyProps {
  content: string;
  onOpenExternal?: (url: string) => void;
  emptyText?: string | null;
  className?: string;
}

export function MarkdownBody({
  content,
  onOpenExternal,
  emptyText = null,
  className = "",
}: MarkdownBodyProps) {
  const trimmed = content.trim();
  if (!trimmed) {
    if (!emptyText) return null;
    return <p className="text-xs italic text-muted-foreground">{emptyText}</p>;
  }
  return (
    <div className={`markdown-body break-words text-[12.5px] text-foreground ${className}`}>
      <Markdown
        remarkPlugins={[remarkGfm]}
        components={{
          a({ href, children }) {
            const safeUrl = isSafeExternalUrl(href);
            if (!safeUrl) {
              return <span className="text-muted-foreground">{children}</span>;
            }
            return (
              <a
                href={safeUrl}
                onClick={(event) => {
                  event.preventDefault();
                  if (onOpenExternal) {
                    onOpenExternal(safeUrl);
                  }
                }}
                className="cursor-pointer text-info-foreground underline underline-offset-2"
              >
                {children}
              </a>
            );
          },
          img({ src, alt }) {
            const safeSrc = isSafeMarkdownImageUrl(src);
            if (!safeSrc) {
              return (
                <span className="inline-block rounded bg-secondary px-1.5 py-0.5 text-[11px] text-muted-foreground">
                  [image: {alt?.trim() || "blocked"}]
                </span>
              );
            }
            return (
              <img
                src={safeSrc}
                alt={alt ?? ""}
                referrerPolicy="no-referrer"
                loading="lazy"
                className="my-1 max-w-full rounded border border-border"
              />
            );
          },
        }}
      >
        {trimmed}
      </Markdown>
    </div>
  );
}
