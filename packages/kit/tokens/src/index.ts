/** The chart palette, mirrored from tokens.css for charting code that needs values, not classes. */
export const chartVars = [
  "var(--chart-1)",
  "var(--chart-2)",
  "var(--chart-3)",
  "var(--chart-4)",
  "var(--chart-5)",
] as const;

/** Page-header and status tones (design.md §4). */
export type Tone = "primary" | "success" | "info" | "warning" | "danger" | "accent";
