import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { send, subscribe } from "../hooks/useIPC";

// dev-plan/78 phase 10a: open rooms on the desktop. The engine holds the
// cloud token and makes every call (room_api); this view never sees it.
// "This agent" can join a room as its own member and answer work there
// while the window is open.

type Member = {
  id: string;
  handle: string;
  display_name: string;
  rank: "owner" | "member" | "agent";
  owner_member_id: string | null;
  adapter: string | null;
};
type RoomT = {
  id: string;
  name: string;
  me: Member | null;
  my_default_agent_id: string | null;
  members: Member[];
};
type Att = { id: string; name: string; size?: number; url?: string };
type Msg = {
  id: string;
  author_id: string;
  text: string;
  handoffs: string[];
  in_reply_to: string | null;
  attachments: Att[];
  created_at: string | null;
};
type Work = { agent_id: string; status: string };
type Joined = { room_id: string; member_id: string; handle: string; watching: boolean };

const HANDLE_CHARS = "0-9A-Za-z_.\\-\\u0E00-\\u0E7F";
const MENTION_RE = new RegExp(`(?<![${HANDLE_CHARS}@])@([${HANDLE_CHARS}]+)`, "g");

let seq = 0;
const waiting = new Map<number, (r: { status: number; body: unknown; error?: string }) => void>();
let hooked = false;

function hook() {
  if (hooked) return;
  hooked = true;
  subscribe((m) => {
    if (m.type !== "room_api_result") return;
    const id = m.req_id as number;
    const done = waiting.get(id);
    if (done) {
      waiting.delete(id);
      done({ status: m.status as number, body: m.body, error: m.error as string | undefined });
    }
  });
}

async function call<T>(method: string, path: string, body?: unknown): Promise<T> {
  hook();
  const req_id = ++seq;
  const r = await new Promise<{ status: number; body: unknown; error?: string }>((resolve) => {
    waiting.set(req_id, resolve);
    send({ type: "room_api", req_id, method, path: `/api/rooms${path}`, body: body ?? null });
  });
  if (r.error) throw new Error(r.error);
  if (r.status >= 300) {
    const d = (r.body as { detail?: unknown })?.detail;
    throw new Error(typeof d === "string" ? d : `ผิดพลาด (${r.status})`);
  }
  return r.body as T;
}

function once<T>(type: string, match: (m: Record<string, unknown>) => boolean, fire: () => void): Promise<T> {
  return new Promise((resolve) => {
    const off = subscribe((m) => {
      if (m.type === type && match(m)) {
        off();
        resolve(m as unknown as T);
      }
    });
    fire();
  });
}

function mentioned(text: string, members: Member[]): Member[] {
  const byLen = [...members].sort((a, b) => b.handle.length - a.handle.length);
  const out: Member[] = [];
  for (const m of text.matchAll(MENTION_RE)) {
    const run = m[1].toLowerCase();
    const hit = byLen.find((x) => run.startsWith(x.handle.toLowerCase()));
    if (hit && !out.includes(hit)) out.push(hit);
  }
  return out;
}

const cells = (line: string) =>
  line.trim().replace(/^\|/, "").replace(/\|$/, "").split("|").map((c) => c.trim());

function Inline({ text }: { text: string }) {
  return (
    <>
      {text.split(/(\*\*[^*\n]+\*\*|`[^`\n]+`)/g).map((p, i) =>
        p.startsWith("**") && p.endsWith("**") && p.length > 4 ? (
          <strong key={i}>{p.slice(2, -2)}</strong>
        ) : p.startsWith("`") && p.endsWith("`") && p.length > 2 ? (
          <code key={i}>{p.slice(1, -1)}</code>
        ) : (
          p
        ),
      )}
    </>
  );
}

function Rich({ text }: { text: string }) {
  const lines = text.split("\n");
  const out: React.ReactNode[] = [];
  const isRow = (l: string) => /^\s*\|.*\|\s*$/.test(l);
  let i = 0;
  while (i < lines.length) {
    if (isRow(lines[i])) {
      const rows: string[][] = [];
      while (i < lines.length && isRow(lines[i])) {
        if (!/^\s*\|[\s:|-]+\|\s*$/.test(lines[i])) rows.push(cells(lines[i]));
        i++;
      }
      out.push(
        <table key={`t${i}`} className="my-1 text-[13px] border-collapse">
          <tbody>
            {rows.map((r, ri) => (
              <tr key={ri}>
                {r.map((c, ci) => (
                  <td
                    key={ci}
                    className="px-2.5 py-0.5"
                    style={{
                      border: "1px solid var(--border)",
                      background: ri === 0 ? "var(--bg-tertiary)" : undefined,
                      fontWeight: ri === 0 ? 600 : undefined,
                    }}
                  >
                    <Inline text={c} />
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>,
      );
      continue;
    }
    const start = i;
    while (i < lines.length && !isRow(lines[i])) i++;
    out.push(
      <span key={`p${start}`}>
        <Inline text={lines.slice(start, i).join("\n")} />
        {i < lines.length ? "\n" : ""}
      </span>,
    );
  }
  return <>{out}</>;
}

const btn = "px-2.5 py-1 rounded text-xs border";
const btnStyle = { borderColor: "var(--border)", color: "var(--text-primary)" };
const primary = { background: "var(--accent)", color: "var(--accent-fg)", borderColor: "var(--accent)" };

export function RoomsView({ active }: { active: boolean }) {
  const [rooms, setRooms] = useState<RoomT[] | null>(null);
  const [error, setError] = useState("");
  const [sel, setSel] = useState<string | null>(null);
  const [joined, setJoined] = useState<Joined[]>([]);

  const load = useCallback(() => {
    call<RoomT[]>("GET", "")
      .then((r) => {
        setRooms(r);
        setError("");
        setSel((s) => s ?? r[0]?.id ?? null);
      })
      .catch((e) => setError(String(e.message || e)));
  }, []);

  const loadJoined = useCallback(() => {
    once<{ joined: Joined[] }>("room_agent_status_result", () => true, () =>
      send({ type: "room_agent_status" }),
    ).then((r) => setJoined(r.joined));
  }, []);

  useEffect(() => {
    if (active && rooms === null) {
      load();
      loadJoined();
    }
  }, [active, rooms, load, loadJoined]);

  if (error && !rooms) {
    return (
      <div className="p-6 text-sm" style={{ color: "var(--text-secondary)" }}>
        <p>เปิดห้องแชตไม่ได้: {error}</p>
        <p className="mt-2">ห้องแชตอยู่บน thClaws Cloud ลงชื่อเข้าใช้ cloud ก่อน (เมนู Settings → Cloud)</p>
        <button className={`${btn} mt-3`} style={btnStyle} onClick={load}>
          ลองใหม่
        </button>
      </div>
    );
  }

  return (
    <div className="h-full flex" style={{ background: "var(--bg-primary)", color: "var(--text-primary)" }}>
      <aside className="w-52 shrink-0 p-3 overflow-y-auto" style={{ borderRight: "1px solid var(--border)" }}>
        <div className="flex items-center mb-2">
          <h3 className="font-semibold text-sm">ห้องแชต</h3>
          <button className="ml-auto text-xs" style={{ color: "var(--text-secondary)" }} onClick={load}>
            รีเฟรช
          </button>
        </div>
        {(rooms ?? []).map((r) => {
          const here = joined.find((j) => j.room_id === r.id);
          return (
            <div
              key={r.id}
              onClick={() => setSel(r.id)}
              className="px-2.5 py-2 rounded cursor-pointer text-sm"
              style={{ background: sel === r.id ? "var(--bg-tertiary)" : "transparent", fontWeight: sel === r.id ? 600 : 400 }}
            >
              {r.name}
              <div className="text-[11px]" style={{ color: "var(--text-secondary)" }}>
                {r.me?.rank === "owner" ? "เจ้าของ" : "สมาชิก"}
                {here ? ` · agent นี้คือ @${here.handle}` : ""}
              </div>
            </div>
          );
        })}
        {rooms && rooms.length === 0 && (
          <p className="text-xs" style={{ color: "var(--text-secondary)" }}>
            ยังไม่มีห้อง สร้างหรือรับคำเชิญได้ที่ thClaws Cloud
          </p>
        )}
      </aside>
      <section className="flex-1 min-w-0">
        {sel ? (
          <RoomView
            key={sel}
            id={sel}
            active={active}
            here={joined.find((j) => j.room_id === sel) ?? null}
            onJoined={loadJoined}
          />
        ) : (
          <p className="p-6 text-sm" style={{ color: "var(--text-secondary)" }}>
            เลือกห้องทางซ้าย
          </p>
        )}
      </section>
    </div>
  );
}

function RoomView({
  id,
  active,
  here,
  onJoined,
}: {
  id: string;
  active: boolean;
  here: Joined | null;
  onJoined: () => void;
}) {
  const [room, setRoom] = useState<RoomT | null>(null);
  const [msgs, setMsgs] = useState<Msg[]>([]);
  const [busy, setBusy] = useState<Work[]>([]);
  const [text, setText] = useState("");
  const [replyTo, setReplyTo] = useState<Msg | null>(null);
  const [files, setFiles] = useState<Att[]>([]);
  const [note, setNote] = useState("");
  const [handle, setHandle] = useState("");
  const [joinOpen, setJoinOpen] = useState(false);
  const after = useRef(0);
  const bottom = useRef<HTMLDivElement>(null);
  const fileInput = useRef<HTMLInputElement>(null);

  const loadRoom = useCallback(() => call<RoomT>("GET", `/${id}`).then(setRoom), [id]);

  useEffect(() => {
    if (!active) return;
    let live = true;
    after.current = 0;
    setMsgs([]);
    loadRoom().catch((e) => setNote(String(e.message || e)));
    let started = false;
    (async () => {
      while (live) {
        try {
          const ev = await call<{ after: number; messages: Msg[]; busy: Work[] }>(
            "GET",
            `/${id}/events?after=${after.current}&wait=${started ? 20 : 0}`,
          );
          if (!live) break;
          if (ev.messages.length) {
            after.current = ev.after;
            setMsgs((m) => [...m, ...ev.messages]);
            if (started) loadRoom().catch(() => undefined);
          }
          setBusy(ev.busy);
          started = true;
        } catch {
          await new Promise((r) => setTimeout(r, 3000));
        }
      }
    })();
    return () => {
      live = false;
    };
  }, [id, active, loadRoom]);

  useEffect(() => {
    bottom.current?.scrollIntoView({ block: "end" });
  }, [msgs.length]);

  const members = useMemo(() => room?.members ?? [], [room]);
  const byId = useMemo(() => Object.fromEntries(members.map((m) => [m.id, m])), [members]);
  const me = room?.me ?? null;

  const chip = useMemo(() => {
    if (!me) return "";
    const named = mentioned(text, members).filter((m) => m.rank === "agent");
    const go = named.filter((a) => a.owner_member_id === me.id);
    const other = named.filter((a) => a.owner_member_id !== me.id);
    if (named.length) {
      return [
        go.length ? `ถึง ${go.map((a) => "@" + a.handle).join(", ")}` : "",
        other.length ? `@${other.map((a) => a.handle).join(", @")} รอเจ้าของกดส่งต่อ` : "",
      ]
        .filter(Boolean)
        .join(" · ");
    }
    if (replyTo) {
      const a = byId[replyTo.author_id];
      if (a?.rank === "agent" && a.owner_member_id === me.id) return `ถึง @${a.handle} · ตอบกลับ`;
    }
    const d = room?.my_default_agent_id ? byId[room.my_default_agent_id] : null;
    if (d) return `ถึง @${d.handle} · agent ประจำตัวคุณ`;
    return "ส่งถึงคนในห้องเท่านั้น";
  }, [text, members, me, replyTo, byId, room]);

  async function post() {
    const t = text.trim();
    if (!t) return;
    try {
      await call("POST", `/${id}/messages`, {
        text: t,
        in_reply_to: replyTo?.id ?? null,
        attachments: files.map((f) => f.id),
      });
      setText("");
      setFiles([]);
      setReplyTo(null);
      setNote("");
    } catch (e) {
      setNote(String((e as Error).message));
    }
  }

  async function handoff(m: Msg, agentId: string) {
    try {
      await call("POST", `/${id}/messages/${m.id}/handoff`, { agent_id: agentId });
    } catch (e) {
      setNote(String((e as Error).message));
    }
  }

  async function attach(f: File) {
    const buf = new Uint8Array(await f.arrayBuffer());
    let bin = "";
    for (let i = 0; i < buf.length; i += 0x8000) bin += String.fromCharCode(...buf.subarray(i, i + 0x8000));
    const req_id = ++seq;
    const r = await once<{ id?: string; name: string; error?: string }>(
      "room_upload_result",
      (m) => m.req_id === req_id,
      () => send({ type: "room_upload", req_id, room_id: id, name: f.name, data: btoa(bin) }),
    );
    if (r.error || !r.id) setNote(r.error ?? "แนบไฟล์ไม่ได้");
    else setFiles((x) => [...x, { id: r.id!, name: r.name }]);
  }

  async function save(a: Att) {
    const r = await once<{ path?: string; error?: string }>(
      "room_download_result",
      (m) => m.file_id === a.id,
      () => send({ type: "room_download", room_id: id, file_id: a.id, name: a.name }),
    );
    setNote(r.error ? `ดาวน์โหลดไม่ได้: ${r.error}` : `บันทึกไว้ที่ ${r.path}`);
  }

  async function joinRoom(join: boolean) {
    const r = await once<{ ok: boolean; error?: string }>(
      "room_agent_result",
      (m) => m.room_id === id,
      () => send({ type: join ? "room_agent_join" : "room_agent_leave", room_id: id, handle: handle.trim() }),
    );
    if (!r.ok) setNote(r.error ?? "ไม่สำเร็จ");
    else {
      setJoinOpen(false);
      setNote(join ? `agent นี้เข้าห้องแล้วในชื่อ @${handle.trim()}` : "เอา agent นี้ออกจากห้องแล้ว");
    }
    onJoined();
    loadRoom().catch(() => undefined);
  }

  if (!room) return <p className="p-6 text-sm">กำลังโหลด…</p>;
  const working = new Set(busy.filter((w) => w.status === "running").map((w) => w.agent_id));
  const agents = members.filter((m) => m.rank === "agent");
  const people = members.filter((m) => m.rank !== "agent");
  const sub = { color: "var(--text-secondary)" };

  return (
    <div className="h-full flex">
      <div className="flex-1 min-w-0 flex flex-col p-3 gap-2">
        <h2 className="font-semibold">{room.name}</h2>
        <div
          className="flex-1 overflow-y-auto rounded p-3"
          style={{ border: "1px solid var(--border)", background: "var(--bg-secondary)" }}
        >
          {msgs.length === 0 && <p className="text-sm" style={sub}>ยังไม่มีข้อความ</p>}
          {msgs.map((m) => {
            const a = byId[m.author_id];
            const isAgent = a?.rank === "agent";
            const owner = isAgent && a.owner_member_id ? byId[a.owner_member_id] : null;
            const quoted = m.in_reply_to ? msgs.find((x) => x.id === m.in_reply_to) : null;
            const mine = m.handoffs.map((h) => byId[h]).filter((x) => x && x.owner_member_id === me?.id);
            return (
              <div key={m.id} data-testid="room-msg" className="py-2" style={{ borderBottom: "1px solid var(--border)" }}>
                <div className="flex gap-2 items-baseline">
                  <strong className="text-[13px]" style={{ color: isAgent ? "var(--accent)" : undefined }}>
                    {isAgent ? "🤖 " : ""}@{a?.handle ?? "?"}
                  </strong>
                  {owner && <span className="text-[11px]" style={sub}>agent ของ @{owner.handle}</span>}
                  <span className="text-[11px] ml-auto" style={sub}>
                    {m.created_at ? new Date(m.created_at).toLocaleTimeString() : ""}
                  </span>
                </div>
                {quoted && (
                  <div className="text-xs my-1 pl-2" style={{ ...sub, borderLeft: "3px solid var(--border)" }}>
                    @{byId[quoted.author_id]?.handle}: {quoted.text.slice(0, 120)}
                  </div>
                )}
                <div className="text-sm whitespace-pre-wrap break-words">
                  <Rich text={m.text} />
                </div>
                {m.attachments?.length > 0 && (
                  <div className="flex gap-1.5 mt-1 flex-wrap">
                    {m.attachments.map((f) => (
                      <button key={f.id} className={btn} style={btnStyle} onClick={() => save(f)}>
                        📎 {f.name}
                      </button>
                    ))}
                  </div>
                )}
                <div className="flex gap-1.5 mt-1">
                  <button className="text-xs" style={sub} onClick={() => setReplyTo(m)}>
                    ตอบกลับ
                  </button>
                  {mine.map((x) => (
                    <button key={x!.id} className={btn} style={primary} onClick={() => handoff(m, x!.id)}>
                      ส่งต่อให้ @{x!.handle}
                    </button>
                  ))}
                </div>
              </div>
            );
          })}
          <div ref={bottom} />
        </div>
        {replyTo && (
          <div className="text-xs flex gap-2" style={sub}>
            ตอบกลับ @{byId[replyTo.author_id]?.handle}: {replyTo.text.slice(0, 80)}
            <button onClick={() => setReplyTo(null)}>✕</button>
          </div>
        )}
        {files.length > 0 && (
          <div className="flex gap-1.5 flex-wrap">
            {files.map((f) => (
              <span key={f.id} className={btn} style={btnStyle}>
                📎 {f.name}{" "}
                <button onClick={() => setFiles((x) => x.filter((y) => y.id !== f.id))}>✕</button>
              </span>
            ))}
          </div>
        )}
        <div className="text-xs" data-testid="route-chip" style={sub}>
          {chip}
        </div>
        <div className="flex gap-2">
          <button className={btn} style={btnStyle} title="แนบไฟล์" onClick={() => fileInput.current?.click()}>
            📎
          </button>
          <input
            ref={fileInput}
            type="file"
            className="hidden"
            onChange={(e) => {
              const f = e.target.files?.[0];
              if (f) attach(f);
              e.target.value = "";
            }}
          />
          <textarea
            value={text}
            onChange={(e) => setText(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                e.preventDefault();
                post();
              }
            }}
            rows={2}
            placeholder="พิมพ์ข้อความ ใช้ @ชื่อ เพื่อสั่ง agent ของคุณ"
            className="flex-1 rounded px-2.5 py-1.5 text-sm resize-none"
            style={{ border: "1px solid var(--border)", background: "var(--bg-primary)", color: "var(--text-primary)" }}
          />
          <button className={btn} style={primary} onClick={post}>
            ส่ง
          </button>
        </div>
        {note && <div className="text-xs" style={sub}>{note}</div>}
      </div>
      <aside className="w-56 shrink-0 p-3 overflow-y-auto text-sm" style={{ borderLeft: "1px solid var(--border)" }}>
        <div className="font-semibold mb-1">agent นี้ในห้อง</div>
        {here ? (
          <div data-testid="this-agent">
            <div>
              🤖 @{here.handle}{" "}
              <span className="text-[11px]" style={sub}>
                {here.watching ? "· รอรับงาน" : "· ไม่ได้รอรับงาน"}
              </span>
            </div>
            <p className="text-[11px] mt-1" style={sub}>
              ตอบงานในห้องนี้ขณะที่หน้าต่างนี้เปิดอยู่ คนอื่นสั่งไม่ได้ ต้องให้คุณกดส่งต่อ
            </p>
            <button className={`${btn} mt-2`} style={btnStyle} onClick={() => joinRoom(false)}>
              เอาออกจากห้อง
            </button>
          </div>
        ) : joinOpen ? (
          <div className="flex flex-col gap-1.5">
            <input
              value={handle}
              onChange={(e) => setHandle(e.target.value)}
              placeholder="ชื่อในห้อง เช่น เดสก์"
              className="rounded px-2 py-1 text-sm"
              style={{ border: "1px solid var(--border)", background: "var(--bg-primary)", color: "var(--text-primary)" }}
            />
            <p className="text-[11px]" style={sub}>
              agent นี้จะอ่านข้อความทั้งห้องได้ และทุกคนในห้องเห็นทุกอย่างที่มันตอบ
            </p>
            <button className={btn} style={primary} disabled={!handle.trim()} onClick={() => joinRoom(true)}>
              เพิ่มเข้าห้อง
            </button>
          </div>
        ) : (
          <button className={btn} style={primary} onClick={() => setJoinOpen(true)}>
            เพิ่ม agent นี้เข้าห้อง
          </button>
        )}
        <div className="font-semibold mt-4 mb-1">คน</div>
        {people.map((p) => (
          <div key={p.id}>
            @{p.handle}
            {p.id === me?.id ? <span style={sub}> (คุณ)</span> : null}
            {p.rank === "owner" ? <span className="text-[11px]" style={sub}> เจ้าของ</span> : null}
          </div>
        ))}
        <div className="font-semibold mt-4 mb-1">agent</div>
        {agents.map((a) => (
          <div key={a.id}>
            🤖 @{a.handle}
            {working.has(a.id) ? <span className="text-[11px]" style={sub}> กำลังทำงาน…</span> : null}
            <div className="text-[11px]" style={sub}>
              ของ @{a.owner_member_id ? byId[a.owner_member_id]?.handle : "?"}
            </div>
          </div>
        ))}
      </aside>
    </div>
  );
}
