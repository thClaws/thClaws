import { useEffect, useMemo, useRef, useState } from "react";
import { BookText } from "lucide-react";
import {
  countUse,
  fillPrompt,
  libraryAvailable,
  loadPrompts,
  type LibraryPrompt,
} from "./promptLibrary";

const SHARED_TH = { private: "ส่วนตัว", course: "รายวิชา", org: "ทั้งองค์กร" } as const;

const field: React.CSSProperties = {
  background: "var(--bg-tertiary)",
  color: "var(--text-primary)",
  border: "1px solid var(--border)",
};

/// The composer's prompt button: search the library, fill the variables, and
/// put the text in the chat box. It never sends — the person reads it first.
export function PromptPicker({
  disabled,
  onInsert,
}: {
  disabled: boolean;
  onInsert: (text: string) => void;
}) {
  const [available, setAvailable] = useState(false);
  const [open, setOpen] = useState(false);
  const [prompts, setPrompts] = useState<LibraryPrompt[] | null>(null);
  const [error, setError] = useState(false);
  const [query, setQuery] = useState("");
  const [category, setCategory] = useState("");
  const [picked, setPicked] = useState<LibraryPrompt | null>(null);
  const [values, setValues] = useState<Record<string, string>>({});
  const rootRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    let live = true;
    libraryAvailable().then((ok) => live && setAvailable(ok));
    return () => {
      live = false;
    };
  }, []);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (!rootRef.current?.contains(e.target as Node)) setOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  const categories = useMemo(
    () => [...new Set((prompts ?? []).map((p) => p.category).filter((c): c is string => !!c))].sort(),
    [prompts],
  );
  const shown = useMemo(() => {
    const words = query.toLowerCase().split(/\s+/).filter(Boolean);
    return (prompts ?? [])
      .filter((p) => !category || p.category === category)
      .filter((p) => {
        const hay = `${p.title} ${p.description ?? ""} ${p.body}`.toLowerCase();
        return words.every((w) => hay.includes(w));
      })
      .sort((a, b) => b.my_uses - a.my_uses);
  }, [prompts, query, category]);

  if (!available) return null;

  const toggle = () => {
    if (open) {
      setOpen(false);
      return;
    }
    setOpen(true);
    setPicked(null);
    setError(false);
    loadPrompts().then(setPrompts, () => setError(true));
  };

  const insert = (p: LibraryPrompt, v: Record<string, string>) => {
    countUse(p.id);
    onInsert(fillPrompt(p, v));
    setOpen(false);
    setPicked(null);
  };

  const pick = (p: LibraryPrompt) => {
    if (p.variables.length === 0) {
      insert(p, {});
      return;
    }
    setValues(Object.fromEntries(p.variables.map((v) => [v.name, v.default])));
    setPicked(p);
  };

  const missing = picked?.variables.some((v) => !v.default && !values[v.name]?.trim()) ?? false;

  return (
    <div ref={rootRef} className="relative">
      <button
        type="button"
        onClick={toggle}
        disabled={disabled}
        aria-label="คลังพรอมป์"
        aria-expanded={open}
        title="คลังพรอมป์"
        className="px-2 py-2 rounded text-sm transition-colors inline-flex items-center justify-center"
        style={{
          ...field,
          color: open ? "var(--accent)" : "var(--text-primary)",
          cursor: disabled ? "not-allowed" : "pointer",
          minHeight: "36px",
        }}
      >
        <BookText size={16} />
      </button>
      {open && (
        <div
          role="dialog"
          aria-label="คลังพรอมป์"
          className="absolute left-0 bottom-full mb-2 rounded-lg border shadow-xl flex flex-col"
          style={{
            background: "var(--bg-secondary)",
            borderColor: "var(--border)",
            width: "min(440px, 85vw)",
            maxHeight: 420,
            zIndex: 30,
          }}
          onKeyDown={(e) => {
            if (e.key !== "Escape") return;
            e.stopPropagation();
            if (picked) setPicked(null);
            else setOpen(false);
          }}
        >
          {picked ? (
            // Not a <form>: the composer around this is one, and forms can't nest.
            <div className="p-3 overflow-y-auto flex flex-col gap-2 text-sm">
              <strong>{picked.title}</strong>
              {picked.variables.map((v, i) => (
                <label key={v.name} className="flex flex-col gap-1">
                  <span style={{ color: "var(--text-secondary)" }}>{v.name}</span>
                  <input
                    autoFocus={i === 0}
                    value={values[v.name] ?? ""}
                    onChange={(e) => setValues({ ...values, [v.name]: e.target.value })}
                    onKeyDown={(e) => {
                      if (e.key !== "Enter" || e.nativeEvent.isComposing) return;
                      e.preventDefault();
                      if (!missing) insert(picked, values);
                    }}
                    className="px-2 py-1.5 rounded outline-none"
                    style={field}
                  />
                </label>
              ))}
              <div
                className="rounded p-2 text-xs whitespace-pre-wrap overflow-y-auto"
                style={{ background: "var(--bg-primary)", maxHeight: 130 }}
              >
                {fillPrompt(picked, values)}
              </div>
              <div className="flex gap-2 justify-end">
                <button type="button" className="px-3 py-1.5 rounded" style={field} onClick={() => setPicked(null)}>
                  กลับ
                </button>
                <button
                  type="button"
                  onClick={() => insert(picked, values)}
                  disabled={missing}
                  className="px-3 py-1.5 rounded font-medium"
                  style={{
                    background: "var(--accent)",
                    color: "var(--accent-fg, #fff)",
                    opacity: missing ? 0.5 : 1,
                  }}
                >
                  ใส่ในช่องแชท
                </button>
              </div>
            </div>
          ) : (
            <>
              <div className="p-2 flex gap-2" style={{ borderBottom: "1px solid var(--border)" }}>
                <input
                  autoFocus
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key !== "Enter" || e.nativeEvent.isComposing) return;
                    e.preventDefault();
                    if (shown.length > 0) pick(shown[0]);
                  }}
                  placeholder="ค้นหาพรอมป์"
                  aria-label="ค้นหาพรอมป์"
                  className="flex-1 min-w-0 px-2 py-1.5 rounded text-sm outline-none"
                  style={field}
                />
                {categories.length > 0 && (
                  <select
                    value={category}
                    onChange={(e) => setCategory(e.target.value)}
                    aria-label="หมวด"
                    className="px-1 rounded text-xs"
                    style={{ ...field, maxWidth: "9rem" }}
                  >
                    <option value="">ทุกหมวด</option>
                    {categories.map((c) => (
                      <option key={c}>{c}</option>
                    ))}
                  </select>
                )}
              </div>
              <div className="overflow-y-auto">
                {error || prompts === null || shown.length === 0 ? (
                  <div className="p-3 text-sm" style={{ color: "var(--text-secondary)" }}>
                    {error
                      ? "โหลดคลังพรอมป์ไม่ได้"
                      : prompts === null
                        ? "กำลังโหลด…"
                        : prompts.length === 0
                          ? "ยังไม่มีพรอมป์ สร้างได้ที่หน้าคลังพรอมป์บนเว็บ"
                          : "ไม่พบพรอมป์ที่ค้นหา"}
                  </div>
                ) : (
                  shown.map((p) => (
                    <button
                      key={p.id}
                      type="button"
                      onClick={() => pick(p)}
                      className="w-full text-left px-3 py-2 text-sm block hover:opacity-80"
                      style={{ borderBottom: "1px solid var(--border)" }}
                    >
                      <div className="font-medium">{p.title}</div>
                      <div className="text-xs truncate" style={{ color: "var(--text-secondary)" }}>
                        {p.description || p.body}
                      </div>
                      <div className="text-[11px] mt-0.5" style={{ color: "var(--text-secondary)" }}>
                        {[
                          p.visibility === "course" && p.course ? p.course : SHARED_TH[p.visibility],
                          p.category,
                          `ใช้แล้ว ${p.uses} ครั้ง`,
                        ]
                          .filter(Boolean)
                          .join(" · ")}
                      </div>
                    </button>
                  ))
                )}
              </div>
            </>
          )}
        </div>
      )}
    </div>
  );
}
