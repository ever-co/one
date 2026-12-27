/** A timestamp for a table cell, in the viewer's locale; "—" when absent. */
export function formatDateTime(iso: string | null | undefined): string {
  return iso ? new Date(iso).toLocaleString() : "—";
}
