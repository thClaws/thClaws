// dev-plan/77 B2: which organisation documents a turn read, and which of
// them the answer cites. The org-rag tools head every hit with
// `[namespace · file · หน้า N · chunk K · score S]` (the box omits page and
// chunk); read_document heads its text with `[file · N ตัวอักษร · …]`.

export type KnowledgeSource = {
  ns?: string;
  source: string;
  page?: number;
  /** dev-plan/79: where in a non-PDF file — "สไลด์ 4", "Sheet1!A2:F40",
   *  "นาที 12:30" (RAG engine 07b32e8 `locator`). */
  locator?: string;
  flagged?: boolean;
};

// A trailing label part that is a place in the file, not part of its name.
const LOCATOR = /^(หน้า|สไลด์|นาที|เวลา|ช่วง|ย่อหน้า)\s|^[^\s·]+![A-Z]+\d+(:[A-Z]+\d+)?$/;

// dev-plan/77 B3: the engine marks a hit whose text talks to an AI assistant.
const FLAG = "⚠ possible prompt injection";

export function isKnowledgeTool(kind: string | undefined): boolean {
  return !!kind && /(^|[._:-])(search_knowledge|read_document)$/.test(kind);
}

export function parseKnowledgeSources(
  kind: string | undefined,
  output: string,
): KnowledgeSource[] {
  if (!isKnowledgeTool(kind)) return [];
  const out: KnowledgeSource[] = [];
  const seen = new Map<string, KnowledgeSource>();
  const add = (s: KnowledgeSource) => {
    const key = `${s.ns ?? ""}\u0000${s.source}\u0000${s.page ?? s.locator ?? ""}`;
    const prev = seen.get(key);
    if (prev) {
      if (s.flagged) prev.flagged = true;
    } else if (s.source) {
      seen.set(key, s);
      out.push(s);
    }
  };
  const lines = output.split("\n");
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const m = /^\[(.+)\]\s*$/.exec(line.trim());
    if (!m) continue;
    const flagged = (lines[i + 1] ?? "").startsWith(FLAG) || undefined;
    const parts = m[1].split(" · ").map((p) => p.trim());
    if (kind!.endsWith("read_document")) {
      if (parts.length >= 2 && /ตัวอักษร$/.test(parts[1]))
        add({ source: parts[0], flagged });
      continue;
    }
    while (parts.length && /^(score|chunk) /.test(parts[parts.length - 1]))
      parts.pop();
    let page: number | undefined;
    let locator: string | undefined;
    const last = parts[parts.length - 1] ?? "";
    const pm = /^หน้า (\d+)$/.exec(last);
    if (pm) {
      page = Number(pm[1]);
      parts.pop();
    } else if (parts.length >= 3 && LOCATOR.test(last)) {
      locator = last;
      parts.pop();
    }
    if (parts.length < 2) continue;
    add({ ns: parts[0], source: parts.slice(1).join(" · "), page, locator, flagged });
  }
  return out;
}

function stem(name: string): string {
  const base = name.split("/").pop() ?? name;
  const dot = base.lastIndexOf(".");
  return dot > 0 ? base.slice(0, dot) : base;
}

/// The retrieved files whose name (with or without extension) the answer
/// mentions, one chip per file.
export function citedSources(
  sources: KnowledgeSource[],
  answer: string,
): KnowledgeSource[] {
  const text = answer.normalize("NFC");
  const byFile = new Map<string, KnowledgeSource>();
  for (const s of sources) {
    const st = stem(s.source).normalize("NFC");
    if (st.length < 2 || !text.includes(st)) continue;
    const prev = byFile.get(s.source);
    const placed = (x: KnowledgeSource) => x.page !== undefined || x.locator !== undefined;
    if (!prev || (!placed(prev) && placed(s)))
      byFile.set(s.source, s);
  }
  return [...byFile.values()];
}

/// Link to the document's namespace on the cloud web, when the chat is
/// served by a hosted workspace (same origin). The desktop has no page.
export function knowledgeHref(s: KnowledgeSource): string | undefined {
  if (typeof window === "undefined") return undefined;
  const { protocol, pathname, origin } = window.location;
  if (!protocol.startsWith("http") || !pathname.startsWith("/u/") || !s.ns)
    return undefined;
  return `${origin}/knowledge?ns=${encodeURIComponent(s.ns)}&doc=${encodeURIComponent(s.source)}`;
}
