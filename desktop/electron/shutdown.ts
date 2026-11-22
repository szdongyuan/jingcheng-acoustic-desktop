/** Only an explicit backend acknowledgement can authorize killing the sidecar. */
export function isShutdownConfirmed(result: unknown): boolean {
  return typeof result === "object" && result !== null &&
    !Array.isArray(result) && (result as Record<string, unknown>).ok === true;
}
