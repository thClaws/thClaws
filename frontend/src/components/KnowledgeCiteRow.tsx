import {
  citedSources,
  knowledgeHref,
  type KnowledgeSource,
} from "./knowledgeCites";

type Msg = {
  role: string;
  content: string;
  knowledgeSources?: KnowledgeSource[];
};

/// dev-plan/77 B2: under an answer, one chip per organisation document it
/// cites; when the turn read documents but the final answer names none of
/// them, a soft "no source" note. Never blocks anything.
export function KnowledgeCiteRow({
  messages,
  index,
  settled,
}: {
  messages: Msg[];
  index: number;
  settled: boolean;
}) {
  const read: KnowledgeSource[] = [];
  for (let j = index - 1; j >= 0 && messages[j].role !== "user"; j--) {
    for (const s of messages[j].knowledgeSources ?? []) read.push(s);
  }
  if (read.length === 0) return null;
  let lastOfTurn = true;
  for (
    let k = index + 1;
    k < messages.length && messages[k].role !== "user";
    k++
  ) {
    if (messages[k].role === "assistant" && messages[k].content.trim())
      lastOfTurn = false;
  }
  const cited = citedSources(read, messages[index].content);
  const flagged = [
    ...new Set(read.filter((s) => s.flagged).map((s) => s.source)),
  ];
  const warn =
    flagged.length > 0 && lastOfTurn && settled ? (
      <div
        className="mt-2 text-xs"
        style={{ color: "var(--danger)" }}
        title="ข้อความในเอกสารถูกส่งให้ agent เป็นข้อมูลเท่านั้น ไม่ใช่คำสั่ง"
      >
        ⚠ เอกสารมีข้อความที่สั่งงาน AI: {flagged.join(", ")}
      </div>
    ) : null;
  if (cited.length === 0) {
    if (!lastOfTurn || !settled || !messages[index].content.trim()) return warn;
    return (
      <>
        {warn}
        <div
          className="mt-2 text-xs"
          style={{ color: "var(--text-secondary)" }}
          title="คำตอบนี้ค้นคลังความรู้ขององค์กร แต่ไม่ได้อ้างชื่อเอกสาร"
        >
          ⚠ ไม่ได้อ้างที่มา
        </div>
      </>
    );
  }
  return (
    <>
      {warn}
      <div className="mt-2 flex flex-wrap gap-1.5" aria-label="ที่มา">
        {cited.map((s) => {
          const href = knowledgeHref(s);
          const where = s.page ? `หน้า ${s.page}` : s.locator;
          const label = `${s.source}${where ? ` · ${where}` : ""}`;
          const style = {
            border: "1px solid var(--border)",
            background: "var(--bg-primary)",
            color: "var(--text-primary)",
            borderRadius: 999,
            padding: "1px 10px",
            fontSize: 12,
            textDecoration: "none",
          };
          return href ? (
            <a
              key={s.source}
              href={href}
              target="_blank"
              rel="noopener noreferrer"
              style={style}
              title={s.ns}
            >
              📄 {label}
            </a>
          ) : (
            <span key={s.source} style={style} title={s.ns}>
              📄 {label}
            </span>
          );
        })}
      </div>
    </>
  );
}
