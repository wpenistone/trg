import { dlopen, FFIType, ptr, suffix, type Pointer } from "bun:ffi";
import { existsSync } from "node:fs";
import { resolve } from "node:path";

export enum PolicyPreset {
  Interactive = 0,
  Balanced = 1,
  BatterySaver = 2,
  QuietBackground = 3,
  BatchThroughput = 4,
}

export enum QosTier {
  Interactive = 0,
  Normal = 1,
  Efficient = 2,
  Idle = 3,
}

function defaultLibraryPath(): string {
  const env = process.env.TRG_FFI_LIB;
  if (env) return env;
  const prefix = process.platform === "win32" ? "" : "lib";
  const file = `${prefix}trg_ffi.${suffix}`;
  const candidates = [
    resolve(import.meta.dir, `../../target/release/${file}`),
    resolve(import.meta.dir, `../../target/debug/${file}`),
  ];
  for (const path of candidates) {
    if (existsSync(path)) return path;
  }
  return candidates[0]!;
}

const enc = new TextEncoder();
function cstr(value: string): Uint8Array {
  return enc.encode(`${value}\0`);
}

let cachedLib: ReturnType<typeof loadSymbols> | null = null;

function loadSymbols(libPath = defaultLibraryPath()) {
  return dlopen(libPath, {
    trg_host_new: { args: [FFIType.bool], returns: FFIType.ptr },
    trg_host_free: { args: [FFIType.ptr], returns: FFIType.void },
    trg_host_set_policy: { args: [FFIType.ptr, FFIType.u8], returns: FFIType.bool },
    trg_host_enter_focus: { args: [FFIType.ptr], returns: FFIType.ptr },
    trg_focus_drop: { args: [FFIType.ptr], returns: FFIType.void },
    trg_host_should_yield: { args: [FFIType.ptr], returns: FFIType.bool },
    trg_host_preempt_background: { args: [FFIType.ptr], returns: FFIType.void },
    trg_host_decide_threads: {
      args: [FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.bool, FFIType.u64, FFIType.f64],
      returns: FFIType.u64,
    },
    trg_span_begin: {
      args: [FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.u64],
      returns: FFIType.ptr,
    },
    trg_span_finish: { args: [FFIType.ptr, FFIType.u64], returns: FFIType.f64 },
    trg_apply_thread_qos: { args: [FFIType.u8], returns: FFIType.bool },
  });
}

function lib() {
  if (!cachedLib) cachedLib = loadSymbols();
  return cachedLib.symbols;
}

export function applyThreadQos(tier: QosTier): boolean {
  return lib().trg_apply_thread_qos(tier);
}

export class TrgHost {
  private handle: Pointer | null;

  constructor(fast = true) {
    const h = lib().trg_host_new(fast);
    if (!h) throw new Error("failed to initialize TrgHost");
    this.handle = h;
  }

  private raw(): Pointer {
    if (!this.handle) throw new Error("TrgHost already closed");
    return this.handle;
  }

  setPolicy(preset: PolicyPreset): boolean {
    return lib().trg_host_set_policy(this.raw(), preset);
  }

  shouldYield(): boolean {
    return lib().trg_host_should_yield(this.raw());
  }

  preemptBackground(): void {
    lib().trg_host_preempt_background(this.raw());
  }

  withFocus<T>(fn: () => T): T {
    const focus = lib().trg_host_enter_focus(this.raw());
    try {
      return fn();
    } finally {
      if (focus) lib().trg_focus_drop(focus);
    }
  }

  decideThreads(
    actuator: string,
    op: string,
    options: { interactive?: boolean; units?: number; sloMs?: number } = {},
  ): number {
    const a = cstr(actuator);
    const o = cstr(op);
    return Number(
      lib().trg_host_decide_threads(
        this.raw(),
        ptr(a),
        ptr(o),
        options.interactive ?? true,
        BigInt(Math.max(1, options.units ?? 1)),
        options.sloMs ?? 0,
      ),
    );
  }

  span<T>(
    actuator: string,
    op: string,
    units: number,
    threads: number,
    fn: () => T,
  ): { result: T; wallNs: number } {
    const a = cstr(actuator);
    const o = cstr(op);
    const handle = lib().trg_span_begin(
      this.raw(),
      ptr(a),
      ptr(o),
      BigInt(Math.max(1, threads)),
    );
    try {
      const result = fn();
      const wallNs = handle ? lib().trg_span_finish(handle, BigInt(Math.max(1, units))) : 0;
      return { result, wallNs };
    } catch (err) {
      if (handle) lib().trg_span_finish(handle, 1n);
      throw err;
    }
  }

  close(): void {
    if (this.handle) {
      lib().trg_host_free(this.handle);
      this.handle = null;
    }
  }
}
