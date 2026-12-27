/**
 * The live terminal: xterm.js on the console relay's WebSocket. Loaded lazily — xterm is the
 * heaviest thing in the app and only console pages need it.
 */
import "@xterm/xterm/css/xterm.css";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import { Terminal } from "@xterm/xterm";
import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { type ConsoleLog, decodeLogFrame, entryLine } from "./log-frame";

export interface Viewer {
  account: string;
  name: string;
  avatar_url: string | null;
  writable: boolean;
}

export interface TerminalEvents {
  /** `writable` is only present on the attach frame (it is per browser). */
  onState: (state: string, writable: boolean | undefined) => void;
  onPresence: (viewers: Viewer[]) => void;
  onExit: (code: number, reason: string) => void;
  /**
   * A `log` frame (R60): a job event (`checkout`, `save`, `push-back`, `ended`, with its facts)
   * or a log line, which the terminal also shows as one dim line.
   */
  onLog?: (log: ConsoleLog) => void;
  /**
   * What the page may ask of the session: `save` pushes back now, without ending it (R64); `op`
   * sends a typed console v2 op (spec 008) with its own id, so a redelivery takes effect once and
   * two ops never merge; `type` types text into the program without submitting it (control
   * characters become spaces, so nothing presses Enter or drives the terminal for the person).
   */
  onControls?: (controls: SessionControls) => void;
  /** A console v2 control message from the runner (spec 008), checked by the relay. */
  onControl?: (message: unknown) => void;
  /** A console v2 op this page sent was not taken: its id and why (spec 008). */
  onRefused?: (id: string | null, message: string) => void;
  /** The relay has not answered after several tries (`true`), or answers again (`false`). */
  onUnreachable?: (unreachable: boolean) => void;
}

/** What the page may ask of a live session. */
export interface SessionControls {
  save: () => void;
  /** Sends an op; returns its id (a refusal names it). */
  op: (op: Record<string, unknown>) => string;
  type: (text: string) => void;
}

/** Text typed for the person, on one line: control characters (Enter, escapes) become spaces. */
export function oneLine(text: string): string {
  // biome-ignore lint/suspicious/noControlCharactersInRegex: control characters are what it removes
  return text.replace(/[\u0000-\u001f\u007f-\u009f]/g, " ");
}

/** A content-free id for one op. */
function opId(): string {
  return typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
}

/** Tries before a session counts as cannot-connect (the retries go on in the background). */
export const UNREACHABLE_AFTER = 4;

function decode(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function encode(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

export default function LiveTerminal(props: { sessionId: string } & TerminalEvents) {
  let host: HTMLDivElement | undefined;
  let findInput: HTMLInputElement | undefined;
  const [connected, setConnected] = createSignal(false);
  const [finding, setFinding] = createSignal(false);
  let search: SearchAddon | undefined;
  const find = (term: string, back = false) => {
    if (!search || !term) return;
    if (back) search.findPrevious(term);
    else search.findNext(term);
  };

  onMount(() => {
    if (!host) return;
    const term = new Terminal({
      cursorBlink: true,
      fontSize: 13,
      fontFamily: "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace",
      convertEol: false,
      scrollback: 5000,
      theme: { background: "#0b0b0f" },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    search = new SearchAddon();
    term.loadAddon(search);
    // Find (R67): Ctrl/Cmd+Shift+F opens the find bar (plain Ctrl+F stays with the program:
    // readline, vim and less use it). The browser's own find cannot see the terminal's canvas.
    term.attachCustomKeyEventHandler((e) => {
      if (
        e.type === "keydown" &&
        (e.ctrlKey || e.metaKey) &&
        e.shiftKey &&
        e.key.toLowerCase() === "f"
      ) {
        e.preventDefault();
        setFinding(true);
        queueMicrotask(() => findInput?.focus());
        return false;
      }
      return true;
    });
    term.open(host);
    fit.fit();

    let socket: WebSocket | null = null;
    let closed = false;
    let ended = false;
    let retry = 0;
    let timer: number | undefined;

    const send = (frame: unknown) => {
      if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(frame));
    };
    const sendSize = () => send({ kind: "resize", cols: term.cols, rows: term.rows });
    props.onControls?.({
      save: () => send({ kind: "save" }),
      op: (op) => {
        const id = opId();
        send({ kind: "op", op, id });
        return id;
      },
      // A paste, not keystrokes: a program that asked for bracketed paste (as `0` does) reads it
      // as text, so it never answers a one-key prompt.
      type: (text) => {
        term.paste(oneLine(text));
        term.focus();
      },
    });

    const connect = () => {
      timer = undefined;
      if (closed || ended) return;
      const scheme = window.location.protocol === "https:" ? "wss" : "ws";
      socket = new WebSocket(
        `${scheme}://${window.location.host}/rt/console/${encodeURIComponent(props.sessionId)}`,
      );
      socket.onopen = () => {
        retry = 0;
        props.onUnreachable?.(false);
        setConnected(true);
        term.reset();
        sendSize();
      };
      socket.onmessage = (event) => {
        const frame = JSON.parse(String(event.data)) as Record<string, unknown>;
        switch (frame.kind) {
          case "stdout":
            term.write(decode(String(frame.data)));
            break;
          case "error":
            term.write(`\r\n\x1b[31m${String(frame.message)}\x1b[0m\r\n`);
            break;
          case "exit":
            ended = true;
            props.onExit(Number(frame.code), String(frame.reason));
            term.write(`\r\n\x1b[90m[session ended: ${String(frame.reason)}]\x1b[0m\r\n`);
            break;
          case "state":
            props.onState(
              String(frame.state),
              typeof frame.writable === "boolean" ? frame.writable : undefined,
            );
            break;
          case "presence":
            props.onPresence((frame.viewers as Viewer[]) ?? []);
            break;
          case "control":
            props.onControl?.(frame.message);
            break;
          case "refused":
            props.onRefused?.(
              typeof frame.id === "string" ? frame.id : null,
              String(frame.message),
            );
            break;
          case "log": {
            const log = decodeLogFrame(frame);
            if (!log) break;
            if (log.kind === "entry") {
              term.write(`\r\n\x1b[90m${entryLine(log.entry)}\x1b[0m\r\n`);
            }
            props.onLog?.(log);
            break;
          }
        }
      };
      socket.onclose = () => {
        setConnected(false);
        if (closed || ended) return;
        retry = Math.min(retry + 1, 6);
        if (retry >= UNREACHABLE_AFTER) props.onUnreachable?.(true);
        timer = window.setTimeout(connect, 250 * 2 ** retry);
      };
    };
    connect();

    const input = term.onData((data) => send({ kind: "stdin", data: encode(data) }));
    const observer = new ResizeObserver(() => {
      fit.fit();
      sendSize();
    });
    observer.observe(host);

    onCleanup(() => {
      closed = true;
      if (timer !== undefined) window.clearTimeout(timer);
      input.dispose();
      observer.disconnect();
      socket?.close();
      term.dispose();
    });
  });

  return (
    <div class="relative h-full min-h-[24rem] overflow-hidden rounded-lg border border-border bg-[#0b0b0f] p-2">
      <div ref={host} class="h-full w-full" />
      <Show when={finding()}>
        <search>
          <form
            class="absolute top-2 right-3 flex items-center gap-1 rounded bg-black/80 px-2 py-1 text-xs text-white"
            onSubmit={(e) => {
              e.preventDefault();
              find(findInput?.value ?? "");
            }}
          >
            <input
              ref={findInput}
              type="search"
              aria-label="Find in the terminal"
              placeholder="Find"
              class="w-40 bg-transparent outline-none placeholder:text-white/50"
              onKeyDown={(e) => {
                if (e.key === "Escape") {
                  setFinding(false);
                  search?.clearDecorations();
                } else if (e.key === "Enter" && e.shiftKey) {
                  e.preventDefault();
                  find(e.currentTarget.value, true);
                }
              }}
            />
            <button
              type="button"
              class="px-1 text-white/70 hover:text-white"
              aria-label="Close find"
              onClick={() => {
                setFinding(false);
                search?.clearDecorations();
              }}
            >
              ×
            </button>
          </form>
        </search>
      </Show>
      {connected() ? null : (
        <div class="absolute top-2 right-3 rounded bg-black/60 px-2 py-0.5 text-[11px] text-white/70">
          connecting…
        </div>
      )}
    </div>
  );
}
