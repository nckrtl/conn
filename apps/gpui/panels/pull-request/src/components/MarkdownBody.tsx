import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";

interface MarkdownBodyProps {
  content: string;
  onOpenExternal?: (url: string) => void;
  className?: string;
}

export function MarkdownBody({ content, onOpenExternal, className = "" }: MarkdownBodyProps) {
  const trimmed = content.trim();
  if (!trimmed) {
    return <p className="text-xs italic text-muted-foreground">No description provided.</p>;
  }
  return (
    <div className={`markdown-body break-words text-[12.5px] text-foreground ${className}`}>
      <Markdown
        remarkPlugins={[remarkGfm]}
        components={{
          a({ href, children }) {
            const safe =
              typeof href === "string" &&
              (href.startsWith("https://") || href.startsWith("http://"));
            return (
              <a
                href={safe ? href : undefined}
                onClick={(event) => {
                  event.preventDefault();
                  if (safe && href && onOpenExternal) {
                    onOpenExternal(href);
                  }
                }}
                className="cursor-pointer text-info-foreground underline underline-offset-2"
              >
                {children}
              </a>
            );
          },
        }}
      >
        {trimmed}
      </Markdown>
    </div>
  );
}
