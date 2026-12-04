/**
 * The update check, with a seam for the CDP checks.
 *
 * The command itself lives in Rust (`crates/mio-app/src/update.rs`); this is the
 * renderer's half: run the check, swallow every failure, and count the calls so
 * `tools/check-edit-menu.mjs` can prove a click really asked again.
 *
 * The seam exists because the shipped build is, by definition, the newest release
 * at the moment it ships — a real call returns `null`, so the highlight path
 * would never run against a real API. `window.__TAURI_INTERNALS__.invoke` is not
 * writable, so the fake has to be installed on this side of the boundary, the
 * same way `zoom.ts` exposes `__mioApplyZoom`.
 */
import { api, type UpdateInfo } from './ipc'

/** A forced answer for the next check. `undefined` means "ask for real". */
let override: UpdateInfo | null | undefined

let checks = 0

/**
 * The newest release, or `null` when there is none or the check failed.
 *
 * Never rejects: offline, rate-limited and proxied all mean the same thing to a
 * user, which is nothing at all.
 */
export async function findUpdate(): Promise<UpdateInfo | null> {
  checks += 1
  if (override !== undefined) return override
  try {
    return await api.checkUpdate()
  } catch {
    return null
  }
}

interface UpdateDebugHook {
  /** Force the next check to answer with `info`; `null` forces "up to date". */
  fake(info: UpdateInfo | null): void
  /** Go back to asking the real API. */
  reset(): void
  /** How many checks have run since the page loaded. */
  readonly checks: number
}

declare global {
  interface Window {
    __mioUpdate?: UpdateDebugHook
  }
}

export function installUpdateDebugHook(): void {
  window.__mioUpdate = {
    fake(info) {
      override = info
    },
    reset() {
      override = undefined
      checks = 0
    },
    get checks() {
      return checks
    }
  }
}

