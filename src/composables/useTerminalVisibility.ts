import type { Terminal } from "@xterm/xterm";
import { WebglAddon } from "@xterm/addon-webgl";
import { listen } from "@tauri-apps/api/event";
import { logDebug, logWarn } from "../utils/log";

// WebGL コンテキストはブラウザ全体で上限 (~16) があり、端末数ぶん生成すると
// コンテキストロスの連鎖や compositor 停止 (webview ハング) を招く。
// 可視端末のみロードする方針に加え、保険として同時ロード数に上限を設ける。
// カウンタはモジュールスコープ = 同一 webview 内の全端末で共有。
const MAX_WEBGL_CONTEXTS = 8;
let webglContextCount = 0;

/** オフスクリーン退避後に WebGL を破棄するまでの猶予 (トレイ開閉連打での生成/破棄チャーン回避)。 */
const WEBGL_DISPOSE_DELAY_MS = 5000;

// #444: GPU プロセス終了/コンテキスト復元後、xterm のテクスチャアトラスは同一設定の端末間で
// 共有されたまま中身 (GPU 側 canvas) だけ失われ、描画済み扱いのグリフが空白になる。
// タブ切替や fit では直らないため、ロード中の全 WebGL 端末のアトラスを作り直して再描画する。
// アトラスは共有なので、1 端末だけでなく全端末に対して行う必要がある。
interface LoadedWebgl {
  addon: WebglAddon;
  getTerminal: () => Terminal | null;
  getSessionId: () => number | null;
}
const loadedWebgl = new Set<LoadedWebgl>();
let gpuLostListenerStarted = false;

/** 復元イベントは全端末ぶん一斉に届くため、短時間の連続呼び出しは 1 回にまとめる。 */
const RECOVER_DEBOUNCE_MS = 300;
let recoverTimer: ReturnType<typeof setTimeout> | null = null;
let recoverReasons = new Set<string>();

function recoverAllWebgl(reason: string): void {
  recoverReasons.add(reason);
  if (recoverTimer !== null) return;
  recoverTimer = setTimeout(() => {
    recoverTimer = null;
    const reasons = [...recoverReasons].join("+");
    recoverReasons = new Set();
    doRecoverAllWebgl(reasons);
  }, RECOVER_DEBOUNCE_MS);
}

function doRecoverAllWebgl(reason: string): void {
  logWarn(`[Terminal] WebGL アトラス再構築 reason=${reason} terminals=${loadedWebgl.size}`);
  for (const entry of loadedWebgl) {
    try {
      entry.addon.clearTextureAtlas();
      const t = entry.getTerminal();
      t?.refresh(0, t.rows - 1);
    } catch (e) {
      logWarn(`[Terminal] WebGL アトラス再構築に失敗 sid=${entry.getSessionId()} ${String(e)}`);
    }
  }
}

/** Rust からの GPU プロセス終了通知を (webview ごとに 1 回だけ) 購読する。 */
function ensureGpuLostListener(): void {
  if (gpuLostListenerStarted) return;
  gpuLostListenerStarted = true;
  listen("webview-gpu-lost", () => recoverAllWebgl("gpu-process-exited")).catch(() => {
    gpuLostListenerStarted = false;
  });
}

interface TerminalVisibilityOptions {
  getTerminal: () => Terminal | null;
  /** オフスクリーン div ([data-offscreen]) 配下にいるか */
  isOffscreen: () => boolean;
  /** オフスクリーン時の write 抑制切替 (usePtyWriteBatcher.setSuspended) */
  setWriteSuspended: (suspended: boolean) => void;
  /** ログ用 */
  getSessionId: () => number | null;
}

/**
 * ターミナルのオフスクリーン ↔ 可視 状態に応じたリソース管理。
 *
 * - 可視: WebGL をロード (上限内) し、write 抑制を解除して蓄積分を排出。
 * - オフスクリーン: write を抑制し、猶予後に WebGL を破棄。
 *
 * updateVisibility は DOM reparenting (useTerminalReparenting) と
 * handleTabActivated から呼ばれる。dispose は onUnmounted で呼ぶこと
 * (WebGL カウンタの整合のため terminal.dispose() より前)。
 */
export function useTerminalVisibility(options: TerminalVisibilityOptions) {
  const { getTerminal, isOffscreen, setWriteSuspended, getSessionId } = options;

  let webglAddon: WebglAddon | null = null;
  let loadedRef: LoadedWebgl | null = null;
  let disposeTimer: ReturnType<typeof setTimeout> | null = null;

  function loadWebgl(): void {
    const terminal = getTerminal();
    if (webglAddon || !terminal) return;
    // #421 診断（dev 限定）: WebGL 描画が欠けの原因かを確かめるため DOM レンダラーに固定する
    if (import.meta.env.DEV && import.meta.env.VITE_ORETACHI_DISABLE_WEBGL === "1") return;
    if (webglContextCount >= MAX_WEBGL_CONTEXTS) {
      logDebug(`[Terminal] WebGL load skipped (limit ${MAX_WEBGL_CONTEXTS}) sid=${getSessionId()}`);
      return;
    }
    try {
      const addon = new WebglAddon();
      addon.onContextLoss(() => {
        console.warn("[XTERM] WebGL onContextLoss fired!", { sessionId: getSessionId() });
        disposeWebgl();
        // dispose 後は xterm.js が自動で DOM レンダラーにフォールバック。
        // 明示的に refresh を呼んで再描画させる。
        const t = getTerminal();
        t?.refresh(0, t.rows - 1);
      });
      addon.onAddTextureAtlasCanvas(() => logDebug(`[Terminal] WebGL atlas page added sid=${getSessionId()}`));
      addon.onRemoveTextureAtlasCanvas(() => logDebug(`[Terminal] WebGL atlas page removed sid=${getSessionId()}`));
      terminal.loadAddon(addon);
      webglAddon = addon;
      webglContextCount++;
      // xterm 自身の console.log/warn は attachConsole では log ファイルに届かないため、
      // コンテキストロス/復元を canvas から直接拾って記録する (#444)。
      // webgl 以外の canvas (リンクレイヤ等) にも張るが、イベントは webgl canvas でしか発火しない。
      terminal.element?.querySelectorAll("canvas").forEach((canvas) => {
        canvas.addEventListener("webglcontextlost", () => {
          logWarn(`[Terminal] webglcontextlost sid=${getSessionId()}`);
        });
        canvas.addEventListener("webglcontextrestored", () => {
          logWarn(`[Terminal] webglcontextrestored sid=${getSessionId()}`);
          // dispose 済みの端末のイベントでは再構築しない
          if (webglAddon !== addon) return;
          // xterm の復元処理は共有アトラスを作り直さないことがあるため、全端末で作り直す
          recoverAllWebgl("webglcontextrestored");
        });
      });
      loadedRef = { addon, getTerminal, getSessionId };
      loadedWebgl.add(loadedRef);
      ensureGpuLostListener();
      logDebug(`[Terminal] WebGL loaded sid=${getSessionId()} count=${webglContextCount}`);
    } catch {
      // DOM renderer を使用
    }
  }

  function disposeWebgl(): void {
    if (!webglAddon) return;
    if (loadedRef) {
      loadedWebgl.delete(loadedRef);
      loadedRef = null;
    }
    try {
      webglAddon.dispose();
    } catch {
      // すでに破棄済み等は無視
    }
    webglAddon = null;
    webglContextCount--;
    logDebug(`[Terminal] WebGL disposed sid=${getSessionId()} count=${webglContextCount}`);
  }

  function clearDisposeTimer(): void {
    if (disposeTimer !== null) {
      clearTimeout(disposeTimer);
      disposeTimer = null;
    }
  }

  /** オフスクリーン ↔ 可視 の状態変化を反映する。 */
  function updateVisibility(): void {
    const offscreen = isOffscreen();
    setWriteSuspended(offscreen);
    if (offscreen) {
      if (webglAddon && disposeTimer === null) {
        disposeTimer = setTimeout(() => {
          disposeTimer = null;
          // 猶予中に再可視化されていたら破棄しない
          if (isOffscreen()) {
            disposeWebgl();
            const t = getTerminal();
            t?.refresh(0, t.rows - 1);
          }
        }, WEBGL_DISPOSE_DELAY_MS);
      }
    } else {
      clearDisposeTimer();
      loadWebgl();
    }
  }

  function dispose(): void {
    clearDisposeTimer();
    disposeWebgl();
  }

  return { updateVisibility, dispose, isWebglLoaded: () => webglAddon !== null };
}
