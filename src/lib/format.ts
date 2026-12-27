/* format.ts — how numbers are shown. Its own module so the pure ones (search.ts,
   quickfind.ts) can use it without importing the store. */

// Fixed "en-US" so the separator is always a comma. One instance, because it runs
// for every visible card. 20 fraction digits: group thousands, never round.
const NUM = new Intl.NumberFormat("en-US", { maximumFractionDigits: 20 });

export const fmtNum = (n: number): string => NUM.format(n);
