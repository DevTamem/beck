import ReactMarkdown from "react-markdown";
import type { Components } from "react-markdown";
import { openUrl } from "@tauri-apps/plugin-opener";

interface ResultBodyProps {
  text: string;
  isAgy: boolean;
}

interface DirRow {
  kind: "DIR" | "FILE";
  name: string;
}

type Segment =
  | { type: "markdown"; content: string }
  | { type: "entries"; rows: DirRow[] };

const DIR_LINE_RE = /^(?:[-*•]\s+)?\[(DIR|FILE)\]\s+(.+)$/;

function splitSegments(raw: string): Segment[] {
  const lines = raw.split(/\r?\n/);
  const segments: Segment[] = [];
  let mdBuf: string[] = [];
  let rowBuf: DirRow[] = [];

  const flushMd = () => {
    const joined = mdBuf.join("\n").trim();
    if (joined) {
      segments.push({ type: "markdown", content: joined });
    }
    mdBuf = [];
  };

  const flushRows = () => {
    if (rowBuf.length > 0) {
      segments.push({ type: "entries", rows: rowBuf });
      rowBuf = [];
    }
  };

  for (const line of lines) {
    const match = line.trim().match(DIR_LINE_RE);
    if (match) {
      flushMd();
      rowBuf.push({
        kind: match[1] as "DIR" | "FILE",
        name: match[2].trim(),
      });
    } else {
      flushRows();
      mdBuf.push(line);
    }
  }

  flushRows();
  flushMd();
  return segments;
}

function isSafeHttpUrl(href: string | undefined): href is string {
  if (!href) return false;
  return /^https?:\/\//i.test(href.trim());
}

const markdownComponents: Components = {
  p: ({ children }) => (
    <p className="mb-2 text-sm leading-relaxed text-zinc-200 last:mb-0">
      {children}
    </p>
  ),
  h1: ({ children }) => (
    <h1 className="mb-1.5 text-sm font-semibold tracking-tight text-white last:mb-0">
      {children}
    </h1>
  ),
  h2: ({ children }) => (
    <h2 className="mb-1.5 text-sm font-semibold tracking-tight text-white last:mb-0">
      {children}
    </h2>
  ),
  h3: ({ children }) => (
    <h3 className="mb-1 text-[13px] font-medium text-white last:mb-0">
      {children}
    </h3>
  ),
  ul: ({ children }) => (
    <ul className="mb-2 list-disc space-y-1 pl-4 text-sm leading-relaxed text-zinc-200 marker:text-zinc-500 last:mb-0">
      {children}
    </ul>
  ),
  ol: ({ children }) => (
    <ol className="mb-2 list-decimal space-y-1 pl-4 text-sm leading-relaxed text-zinc-200 marker:text-zinc-500 last:mb-0">
      {children}
    </ol>
  ),
  li: ({ children }) => <li className="pl-0.5">{children}</li>,
  strong: ({ children }) => (
    <strong className="font-medium text-white">{children}</strong>
  ),
  em: ({ children }) => <em className="italic text-zinc-300">{children}</em>,
  blockquote: ({ children }) => (
    <blockquote className="mb-2 border-l border-zinc-700 pl-3 text-sm text-zinc-400 last:mb-0">
      {children}
    </blockquote>
  ),
  hr: () => <hr className="my-2.5 border-zinc-800" />,
  pre: ({ children }) => (
    <pre className="beck-scroll my-2 overflow-x-auto rounded-lg border border-zinc-800/90 bg-[#050507] px-3 py-2 font-mono text-xs leading-relaxed text-zinc-200 last:mb-0">
      {children}
    </pre>
  ),
  code: ({ className, children }) => {
    const isBlock = Boolean(className) || String(children).includes("\n");
    if (isBlock) {
      return <code className="font-mono text-xs text-zinc-200">{children}</code>;
    }
    return (
      <code className="rounded border border-zinc-800/90 bg-[#050507] px-1.5 py-0.5 font-mono text-[12px] text-zinc-100">
        {children}
      </code>
    );
  },
  a: ({ href, children }) => {
    if (!isSafeHttpUrl(href)) {
      return <span className="text-zinc-300 underline decoration-zinc-700 underline-offset-2">{children}</span>;
    }
    return (
      <a
        href={href}
        onClick={(e) => {
          e.preventDefault();
          openUrl(href).catch(() => {});
        }}
        className="cursor-pointer text-zinc-100 underline decoration-zinc-600 underline-offset-2 transition-colors hover:text-white hover:decoration-zinc-400"
      >
        {children}
      </a>
    );
  },
};

export function ResultBody({ text, isAgy }: ResultBodyProps) {
  const trimmed = text.trim();
  if (!trimmed) {
    return <p className="text-sm text-zinc-500">(no output)</p>;
  }

  if (!isAgy) {
    return (
      <p className="m-0 whitespace-pre-wrap break-words text-sm leading-relaxed text-zinc-200">
        {trimmed}
      </p>
    );
  }

  const segments = splitSegments(trimmed);

  return (
    <div className="space-y-2">
      {segments.map((seg, idx) =>
        seg.type === "entries" ? (
          <div
            key={idx}
            className="divide-y divide-zinc-900/90 rounded-lg border border-zinc-800/80 bg-[#050507]/85"
          >
            {seg.rows.map((row, rowIdx) => (
              <div
                key={rowIdx}
                className="flex items-center gap-3 px-2.5 py-1.5 text-[13px]"
              >
                <span
                  className={`w-9 shrink-0 font-mono text-[10px] uppercase tracking-wider ${
                    row.kind === "DIR" ? "text-zinc-300" : "text-zinc-500"
                  }`}
                >
                  {row.kind}
                </span>
                <span className="min-w-0 truncate font-mono text-[12.5px] text-zinc-200">
                  {row.name}
                </span>
              </div>
            ))}
          </div>
        ) : (
          <div key={idx}>
            <ReactMarkdown components={markdownComponents}>
              {seg.content}
            </ReactMarkdown>
          </div>
        )
      )}
    </div>
  );
}
