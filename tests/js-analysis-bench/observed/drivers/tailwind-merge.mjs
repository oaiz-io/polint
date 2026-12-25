// Exercises tailwind-merge through its shipped ESM bundle: default and extended
// merges, prefixes, arbitrary values, conflicting utilities, custom validators,
// caching, and class joins. Deterministic with no randomness or clock input.
import assert from "node:assert/strict";
import * as tw from "/bench/pkg/dist/bundle-mjs.mjs";

const {
  twMerge,
  twJoin,
  extendTailwindMerge,
  createTailwindMerge,
  getDefaultConfig,
  mergeConfigs,
  fromTheme,
  validators,
} = tw;

const samples = [
  "px-2 py-1 bg-red hover:bg-dark-red p-3 bg-[#B91C1C]",
  "h-10 w-10 h-min-content size-4",
  "text-sm text-lg font-bold font-[600] leading-6 leading-none",
  "hover:focus:bg-red-500 focus:hover:bg-blue-500 md:p-2 lg:p-4 md:p-6",
  "!p-3 p-2 !m-1 -m-2 m-4",
  "grid grid-cols-2 grid-cols-[1fr,auto] gap-x-2 gap-2",
  "border border-t-2 border-red-500 border-x-[3px] rounded-lg rounded-t-none",
  "shadow-sm shadow-lg shadow-red-500/50 ring-2 ring-offset-2 ring-blue-500",
  "inset-0 inset-x-4 top-2 left-[calc(100%-2rem)] z-10 z-[100]",
  "transition-all duration-200 ease-in-out animate-spin animate-none delay-[300ms]",
  "bg-gradient-to-r from-red-500 via-green-400 to-blue-500 from-10% to-90%",
  "flex flex-col flex-row items-center justify-between justify-center self-start",
  "overflow-hidden overflow-x-auto truncate text-ellipsis line-clamp-2 line-clamp-none",
  "data-[state=open]:bg-accent aria-checked:bg-primary group-hover:opacity-50 peer-focus:ring",
  "[&>*]:p-2 [&_svg]:size-4 *:p-1 supports-[display:grid]:grid",
  "w-[theme(spacing.4)] bg-[url('/img.png')] text-[length:var(--x)] text-[color:var(--y)]",
  "bg-(--my-color) p-(--pad) text-(length:--size)",
  "scale-90 scale-x-110 rotate-45 -rotate-12 translate-x-2 skew-y-3 transform-gpu",
  "outline-none outline-2 outline-offset-2 outline-dashed",
  "divide-y divide-x-2 divide-gray-200 space-x-4 space-y-2",
  "sr-only not-sr-only visible invisible collapse",
  "col-span-2 col-start-1 row-span-full row-end-3 order-first order-2",
  "aspect-video aspect-square aspect-[4/3] object-cover object-center",
  "filter blur-sm blur-none brightness-50 contrast-125 drop-shadow-md grayscale",
  "backdrop-blur backdrop-brightness-75 mix-blend-multiply bg-blend-screen",
  "cursor-pointer select-none pointer-events-none resize-y snap-x snap-mandatory",
  "stroke-2 stroke-red-500 fill-current fill-none",
  "table table-auto border-collapse caption-top",
  "list-disc list-inside decoration-2 underline-offset-4 underline no-underline",
  "tracking-tight tracking-[0.2em] whitespace-nowrap break-words hyphens-auto",
  "container mx-auto max-w-screen-lg max-w-7xl min-h-screen min-w-0",
  "dark:bg-black dark:hover:bg-gray-800 motion-safe:animate-bounce print:hidden",
  "p-2 p-3 p-4",
  "",
];

const firstPass = samples.map((sample) => twMerge(sample));
assert.equal(firstPass[0], "hover:bg-dark-red p-3 bg-[#B91C1C]");
assert.equal(firstPass[firstPass.length - 2], "p-4");
assert.equal(firstPass[firstPass.length - 1], "");

// Cached hits should match the initial merge.
const cachedPass = samples.map((sample) => twMerge(sample));
assert.deepEqual(cachedPass, firstPass);

assert.equal(
  twMerge("p-2", undefined, null, false, ["px-3", ["py-4", ["m-1"]]], 0, "p-5"),
  "m-1 p-5",
);
assert.equal(twMerge("a b", "c", ["d", "e"]), "a b c d e");

assert.equal(
  twJoin("a", "b", ["c", ["d"]], false, null, undefined, "", 0, "e"),
  "a b c d e",
);
assert.equal(twJoin(), "");

const prefixed = extendTailwindMerge({
  cacheSize: 20,
  prefix: "tw",
  override: { classGroups: { "font-weight": ["font-heavy", "font-light"] } },
  extend: {
    classGroups: {
      shadow: [{ shadow: ["100", "200"] }],
      foo: ["foo", "foo-2", { "bar-baz": ["", "1", "2"] }],
    },
    conflictingClassGroups: { foo: ["bar"] },
    theme: { spacing: ["huge"] },
  },
});
assert.equal(
  typeof prefixed("tw:p-2 tw:p-huge tw:shadow-100 tw:shadow-200 tw:font-heavy tw:font-bold foo foo-2 bar-baz"),
  "string",
);
assert.equal(typeof prefixed("tw:hover:p-2 tw:md:p-4 p-3 other"), "string");

const noCache = extendTailwindMerge((config) => ({ ...config, cacheSize: 0 }));
assert.equal(noCache("p-2 p-4 m-1 m-2"), "p-4 m-2");
const chained = extendTailwindMerge(
  { extend: { classGroups: { x: ["x-1", "x-2"] } } },
  (config) => config,
);
assert.equal(chained("x-1 x-2 p-2 p-3"), "x-2 p-3");

const customCreate = createTailwindMerge(() => ({
  cacheSize: 10,
  theme: { colors: ["red", "blue"] },
  classGroups: {
    color: [{ c: [fromTheme("colors"), validators.isArbitraryValue] }],
    size: [{ s: [validators.isNumber, validators.isTshirtSize, validators.isFraction] }],
    len: [{ l: [validators.isArbitraryLength, validators.isInteger, validators.isPercent] }],
  },
  conflictingClassGroups: { color: [], size: ["len"] },
  conflictingClassGroupModifiers: {},
  orderSensitiveModifiers: [],
}));
assert.equal(
  customCreate("c-red c-blue c-[#fff] s-2 s-lg s-1/2 l-[3px] l-10 l-50% unknown"),
  "c-[#fff] s-1/2 l-50% unknown",
);

const mergedCreate = createTailwindMerge(getDefaultConfig, (config) =>
  mergeConfigs(config, { cacheSize: 5, extend: { classGroups: { y: ["y"] } } }),
);
assert.equal(mergedCreate("y p-2 p-1"), "y p-1");

const validatorInputs = [
  "1",
  "1.5",
  "12px",
  "[12px]",
  "[length:1px]",
  "[#fff]",
  "[url(a)]",
  "1/2",
  "xl",
  "2xl",
  "50%",
  "any",
  "[var(--x)]",
  "(--x)",
  "(length:--x)",
  "[image:x]",
  "[shadow:x]",
  "[10px_20px_#000]",
  "[position:x]",
  "[size:x]",
  "[number:3]",
  "[family-name:x]",
  "[weight:7]",
];
let validatorCalls = 0;
for (const fn of Object.values(validators)) {
  for (const input of validatorInputs) {
    assert.equal(typeof fn(input), "boolean");
    validatorCalls += 1;
  }
}
assert.ok(validatorCalls > 0);

const defaultConfig = getDefaultConfig();
const updatedConfig = mergeConfigs(defaultConfig, {
  override: { theme: { color: ["x"] } },
  extend: { theme: { spacing: ["y"] } },
});
assert.ok(updatedConfig.classGroups && updatedConfig.theme);
