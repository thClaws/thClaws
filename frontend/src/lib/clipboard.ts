import { send } from "../hooks/useIPC";

/**
 * Copy text to the user's clipboard.
 *
 * The desktop webview (wry) blocks navigator.clipboard and
 * document.execCommand, so it routes through the native IPC bridge.
 * In --serve browser mode that IPC writes to the SERVER's clipboard, so
 * use the browser clipboard instead — and on plain-HTTP origins, where
 * navigator.clipboard is unavailable, fall back to a temporary textarea
 * with document.execCommand("copy") so the user's own clipboard gets it.
 */
export async function copyTextToClipboard(text: string): Promise<boolean> {
  if (typeof window === "undefined") return false;

  if (window.ipc) {
    send({ type: "clipboard_write", text });
    return true;
  }

  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Permission denied or unavailable in this browser context; fall
      // through to the textarea fallback.
    }
  }

  return copyWithExecCommand(text);
}

function copyWithExecCommand(text: string): boolean {
  const textarea = document.createElement("textarea");
  textarea.value = text;
  textarea.setAttribute("readonly", "");
  textarea.style.position = "fixed";
  textarea.style.top = "0";
  textarea.style.left = "-9999px";
  document.body.appendChild(textarea);
  textarea.focus();
  textarea.select();

  let copied = false;
  try {
    copied = document.execCommand("copy");
  } catch {
    copied = false;
  }
  document.body.removeChild(textarea);
  return copied;
}
