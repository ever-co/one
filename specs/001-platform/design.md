# Design system

**Parent:** [spec 001](spec.md) · **Principle:** XI of the [constitution](../../.specify/memory/constitution.md)

Ever One shares its visual language with Ever Works, so Ever's products look like one family. It is implemented with
SolidJS, shadcn-solid (Kobalte) and Tailwind 4, in the packages of §7.

## 1. Tokens

There is **one semantic layer**: shadcn-style CSS variables in `packages/kit/tokens/src/tokens.css`, with light values on
`:root` and dark values under `.dark`. Components use the semantic name (`bg-card`), never a light/dark pair
(`bg-card dark:bg-card-dark`).

| Token | Light | Dark |
|---|---|---|
| `--background` (main content) | `#ffffff` | `#0a0a0a` |
| `--surface` (app chrome, sidebar) | `#fafafa` | `#0a0a0a` |
| `--surface-secondary` (hover, active nav, table head) | `#f1f5f9` | `#ffffff08` |
| `--surface-tertiary` | `#e2e8f0` | `#334155` |
| `--card` | `#ffffff` | `#ffffff08` |
| `--card-hover` | `#f8fafc` | `#ffffff17` |
| `--foreground` | `#0f172a` | `#e2e8f0` |
| `--muted-foreground` | `#475569` | `#9ca3af` |
| `--subtle-foreground` | `#94a3b8` | `#6b7280` |
| `--border` | `#e2e8f0` | `#ffffff17` |
| `--border-strong` | `#cbd5e1` | `#ffffff17` |
| `--input` | `#e2e8f0` | `#ffffff17` |
| `--primary` (links, focus, accents) | `#2563eb` | `#60a5fa` |
| `--primary-hover` | `#3b82f6` | `#93c5fd` |
| `--action` (primary **button**) | `#000000` | `#ededed` |
| `--action-hover` | `#1a1a1a` | `#ededede6` |
| `--action-foreground` | `#ffffff` | `#000000` |
| `--success` | `#05df72` | same |
| `--warning` | `#f59e0b` | same |
| `--destructive` | `#dc2626` (WCAG AA as text on white and under white text) | `#ef4444`, with `--destructive-foreground` `#0a0a0a` |
| `--info` | `#3b82f6` | same |
| `--ring` | `#2563eb4d` | `#ffffff33` |
| `--brand-purple` / `--brand-indigo` / `--accent-indigo` | `#6209bb` / `#382686` / `#6763ee` | same |
| `--auth-bg` | `#11102d` | same |
| `--chart-1..5` | shadcn neutral chart oklch values | shadcn dark chart values |

The primary **button** is black on white (and `#ededed` on black in dark mode), not blue. Blue is
for links, focus rings, selected tabs and the sign-in submit button.

## 2. Typography

- **No web fonts.** The system UI stack: `-apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto,
  'Helvetica Neue', Arial, sans-serif`. Mono: `'SFMono-Regular', 'SF Mono', Menlo, Monaco,
  Consolas, 'Liberation Mono', monospace`. Shipping no font file also helps the Lighthouse budget.
- The UI is dense: `text-xs` and `text-sm` dominate.
- Page title `text-2xl font-semibold`. Section title `text-xl font-semibold`. Empty-state title
  `text-lg font-semibold`. Auth title `text-3xl font-bold`.
- Small-caps labels and table headers: `text-[11px] uppercase tracking-wide font-medium`, muted.
- Numbers: `tabular-nums tracking-tight`.

## 3. Shape, depth, spacing

- `--radius: 0.625rem`. Buttons use `rounded-md`; inputs, selects, cards and tables `rounded-lg`;
  stat tiles and list cards `rounded-xl`; badges `rounded-full`.
- Shadows are light: `shadow-sm` by default, `shadow-lg` for menus, `shadow-xl` for dialogs.
- Borders are 1px, often at reduced opacity (`border-border/60`). Dark surfaces are layered with
  translucent white (`white/5`, `white/8`) rather than solid greys.
- Content padding steps up with **container queries** on the main column (`@container/main`), not
  with viewport breakpoints: `px-4 → px-6 → px-8`, `py-6 → py-8`, max width `7xl`.
- Thin 6px scrollbars. A 2px top progress bar (`#3b82f6` light, `#60a5fa` dark) during route loads.

## 4. Shell

| Part | Spec |
|---|---|
| Frame | `flex h-screen bg-surface`: sidebar, main column (`flex-1 flex-col overflow-hidden @container/main`) |
| Sidebar | `w-60` expanded, `w-16` collapsed, collapse state in a cookie. Top 60px: org/workspace switcher with logo, collapse button. Nav items: lucide 20px icons with `strokeWidth 1.5`, `text-sm`, `rounded-sm px-4 py-2 gap-3`, active `bg-surface-secondary`. Footer 64px: avatar 32px, name, email, opening an upward menu (Account, Billing, Usage, Docs, Support, Shortcuts, Sign out in red). Mobile: a fixed overlay over a `bg-black/50` backdrop. |
| Header | `h-16 border-b bg-background`. Left: mobile menu, **org + project switcher**. Middle: command palette trigger (Ctrl/Cmd+K). Right: notifications bell (live), theme toggle, help. |
| Page header | 36px `rounded-lg` icon tile, tinted by tone (`bg-{tone}/10 border-{tone}/20 text-{tone}`), `h1 text-2xl font-semibold`, `text-sm` muted subtitle (`max-w-2xl`), right-aligned actions, `mb-6`. |
| Stat tiles | `grid-cols-2 @xl/main:grid-cols-4 gap-3`. Tile: `rounded-xl px-3 py-3 bg-card border`, with a hover border tint and a 1px top-edge glow. |
| Tables | `rounded-lg border border-border/60`, `text-xs`. Head row: `bg-surface-secondary/60 text-[11px] uppercase tracking-wide`. Cells `px-3 py-2`. Row hover `bg-surface-secondary/40`. Focused row `bg-primary/5 ring-1 ring-inset ring-primary/40`. |
| Empty states | Centred `py-12`, round muted icon tile, `text-lg font-semibold` title, `text-sm` muted description (`max-w-sm`), action-style button. |
| Auth pages | Split screen. Left: form, `max-w-md px-12`. Right (≥ `lg`): `--auth-bg` panel with a violet pill badge and a headline. The animation is CSS only. Theme toggle top-right. |

The assistant panel sits between the sidebar and the content: resizable, 380px by default, 350px at least, half the
viewport at most, and a full-screen overlay on mobile. The slot is a plugin region of the shell for signed-in users, and the
`assistant` plugin fills it (decision D9 in [spec.md](spec.md)).

## 5. Components (shadcn-solid on Kobalte, re-skinned)

| Component | Styling |
|---|---|
| Button | Base `rounded-md font-medium gap-2`, focus `ring-2 ring-ring`, disabled `opacity-50`. Variants: `default` (action: black/`#ededed`), `secondary` (bordered), `ghost`, `destructive`, `link`, plus `brand` (blue, used on sign-in submit). Sizes: `sm h-8 px-3 text-xs`, `md h-9 px-4 text-sm`, `lg h-11 px-6`, `icon`. `loading` shows a spinner. |
| Input / Textarea | `rounded-lg text-sm px-4 py-2 bg-card border-input`, focus `border-primary ring-2 ring-primary/20`. Label `text-xs font-medium mb-2`. Error `border-destructive/50` + `text-sm text-destructive`. |
| Select / Combobox | `h-9` (`h-8` small), `rounded-lg`, popover `rounded-lg shadow-sm`, options `rounded-sm`, optional colour dot. |
| Dialog | Backdrop `bg-black/50` (`/70` dark). Panel `bg-surface rounded-lg shadow-xl max-w-lg p-6`, scale 95→100. Footer `flex justify-end gap-3 mt-6`. |
| Dropdown menu | `rounded-lg border shadow-lg bg-surface`. Items `rounded-sm px-2 py-1.5 text-sm`. |
| Tooltip | `bg-gray-900 text-white` (inverted in dark), `rounded-sm px-2 py-1 text-xs`. |
| Switch | `h-5 w-9 rounded-full`. On: primary. Knob 14px. |
| Badge | `rounded-full px-2 py-0.5 text-xs font-medium`. Status tints such as `bg-blue-50 text-blue-600` (`dark:bg-blue-900/20 dark:text-blue-400`). |
| Tabs | Pill tabs: `h-8 rounded-lg border px-3 text-xs font-medium`. Active: `bg-primary text-white`. A segmented variant (`bg-surface-secondary p-1 rounded-lg`) for binary switches. |
| Toast | Light `#f8fafc` background, `#0f172a` text, `#e2e8f0` border. Dark `#0f172a` / `#e2e8f0` / `#334155`. |

**Icons**: `lucide-solid`, default `strokeWidth` 1.5. **Animation**: `tw-animate-css` (MIT).
**Typography plugin**: `@tailwindcss/typography` for rendered docs and markdown.

## 6. Brand

Ever One carries the **Ever** wordmark and mark. A light and a dark logo swap with `dark:hidden` / `hidden dark:block`, so
no JS is involved.

## 7. Implementation home

| Package | Holds |
|---|---|
| `packages/kit/tokens` | The CSS variable sheet above (`tokens.css`) and a TS mirror for charts |
| `packages/kit/theme` | Light-by-default, `prefers-color-scheme`, explicit toggle, no flash (inline pre-paint script, cookie + localStorage) |
| `packages/kit/ui` | shadcn-solid components re-skinned as in §5, with no product logic |
| `packages/shell/shell` | Sidebar, header, switchers, page header, command palette, notification bell: the regions plugins fill |
