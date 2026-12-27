/*
 * The Ever One logo: the Ever lockup, as every Ever product draws it
 * (docs/brand/_ever-logo-lockup.md).
 *
 *   figure    Ever's seven-pointed star in a 32 px box, white under the mark's gradient. It turns
 *             once in 9 s and stands still when the person asks for less motion (`ever-turn`,
 *             packages/kit/tokens).
 *   8 px
 *   wordmark  "ever®" and the word "one" (Fira Sans Light Italic, outlined), in the text colour,
 *             at one unit = one CSS pixel: the "ever" letters are 15.72 px tall, as on
 *             ever.works, ever.team and ever.tech.
 *
 * Both drawings are files of the app (apps/app/public), so the logo adds nothing to the bundle:
 * `/ever-figure.svg` is an image, `/ever-one.svg` a mask over `currentColor`, which follows the
 * theme like text does. The size is fixed. A caller places the logo; it never scales it.
 */

/** The wordmark's box, one unit = one pixel: `/ever-one.svg` has this viewBox. */
const WORDMARK = { width: 110.65, height: 21.5 } as const;

/**
 * The turning figure, in a square box (the star is 40 × 42 and keeps its shape inside it). The box
 * is a class as well as attributes: the base styles give an image `height: auto`. Decorative: the
 * wordmark, or the link around it, names the product.
 */
function Figure(props: { size: 28 | 32 }) {
  return (
    <img
      src="/ever-figure.svg"
      width={props.size}
      height={props.size}
      alt=""
      data-logo-part="figure"
      class={`ever-turn shrink-0 object-contain ${props.size === 32 ? "size-8" : "size-7"}`}
    />
  );
}

/**
 * The lockup: the figure, 8 px, "ever® one". `compact` shows the figure alone, where the shell has
 * room for a mark only (the team switcher): the link or the button around it names it.
 */
export function Logo(props: { compact?: boolean; class?: string }) {
  if (props.compact) {
    return (
      <span data-logo="ever-figure" class={props.class ?? "inline-flex items-center"}>
        <Figure size={28} />
      </span>
    );
  }
  const art = "url(/ever-one.svg) left center / contain no-repeat";
  return (
    <span data-logo="ever-one" class={props.class ?? "flex w-fit items-center gap-2"}>
      <Figure size={32} />
      <span
        role="img"
        aria-label="Ever One"
        data-logo-part="wordmark"
        class="block shrink-0 bg-current"
        style={{
          width: `${WORDMARK.width}px`,
          height: `${WORDMARK.height}px`,
          "-webkit-mask": art,
          mask: art,
        }}
      />
    </span>
  );
}
