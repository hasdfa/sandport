import { $ } from "bun";

const variants = {
  bun: ["--minify"],
  bytecode: ["--bytecode"],
  aot: ["--aot"],
  trim: ["--aot", "--trim"],
};

const target = Bun.argv[2] ?? "bun";
if (Bun.argv.length > 3 || (target !== "--all" && !Object.hasOwn(variants, target))) {
  throw Error("Usage: bun run build:bun [bun|bytecode|aot|trim|--all]");
}
for (const [name, flags] of Object.entries(variants)) {
  if (target !== "--all" && name !== target) continue;
  await $`bun build --compile ${flags} --no-compile-autoload-dotenv --no-compile-autoload-bunfig src/main.ts --outfile dist/bin/sandport-${name}`;
}
