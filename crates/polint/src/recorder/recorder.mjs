// Runtime call recorder of `polint corrections create` and of the JS/TS
// analysis benchmark.
//
// Loaded with `node --expose-internals --import <this file>`, only ever inside
// a sandbox container: no network, no credentials, read-only inputs.
//
// Modes (BENCH_MODE):
//   calls    instrument every function in BENCH_FILES, run BENCH_DRIVER, and
//            record each observed call as (call site, callee) in UTF-8 byte
//            spans of the original source;
//   vitest   inject the same probes into TSX before Vite compiles the app,
//            map worker frames back with the Vite source maps;
//   exports  load every file in BENCH_FILES without instrumentation and record
//            the names it exports.
//
// BENCH_FILES is a JSON list of paths relative to BENCH_ROOT. Without it, every
// source file under BENCH_ROOT outside a nested `node_modules` is selected.
//
// With BENCH_DRIVER_AS_PACKAGE, BENCH_ROOT is an installed package and the
// driver is outside it. The driver then imports that package, and what the
// package can import, as if it were installed next to it.
//
// Output is one JSON document at exit or one per Vitest worker after its suite.
//
// How a call is attributed. Every instrumented function starts with a probe.
// The probe captures structured stack frames: frame 0 is the callee. When
// frame 1 lies in an instrumented file, the frame position is mapped back to
// the original source and the smallest call, `new` or tagged-template
// expression whose callee region holds that position is the call site; a
// position outside any callee region is an implicit call (accessor, coercion,
// iterator protocol) and is recorded apart. When frame 1 is runtime code
// (a builtin such as Array.prototype.map, or node internals) and the next
// in-tree frame is a call site, the call is a callback invoked by the runtime
// on behalf of that site. Calls whose stack reaches no in-tree frame (driver
// calls, promise reactions, timers) are entries, not edges. So is a call below
// which V8 only lists async functions that wait for it.

import { SourceMap, createRequire, isBuiltin, registerHooks, stripTypeScriptTypes } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";
import fs from "node:fs";
import path from "node:path";

const require = createRequire(import.meta.url);
const VITEST = process.env.BENCH_MODE === "vitest";
const RUNTIME = process.env.BENCH_RUNTIME;
const acorn = VITEST ? null : require("internal/deps/acorn/acorn/dist/acorn");

const ROOT = path.resolve(process.env.BENCH_ROOT);
const ROOT_URL = pathToFileURL(ROOT + path.sep).href;
const MODE = process.env.BENCH_MODE;
const OUT = process.env.BENCH_OUT;
const SOURCE_EXTENSIONS = new Set([".js", ".mjs", ".cjs", ".ts", ".mts", ".cts"]);
const PROBE = "__polintBenchEnter";
const SELECTED = process.env.BENCH_FILES
  ? new Set(JSON.parse(process.env.BENCH_FILES))
  : { has: (rel) => !rel.split("/").includes("node_modules") };
const DRIVER = process.env.BENCH_DRIVER && path.resolve(process.env.BENCH_DRIVER);

/** @type {Map<string, FileInfo>} instrumented file path -> mapping info */
const files = new Map();
/** @type {Array<{file: FileInfo, start: number, end: number, name: string}>} */
const functions = [];
const edges = new Map();
/** Ids of the instrumented functions the run entered, from any caller. */
const entered = new Set();
const failures = [];
const transformed = new Set();

function relative(file) {
  return path.relative(ROOT, file).split(path.sep).join("/");
}

function isTypeScript(file) {
  return /\.[cm]?ts$/.test(file);
}

// ---------------------------------------------------------------------------
// Resolution: TypeScript sources import siblings with a `.js` suffix, or with
// no suffix at all as a bundler resolves them.

function resolveTypeScriptSibling(specifier, context, nextResolve) {
  if (/\.[cm]?js$/.test(specifier)) {
    return nextResolve(specifier.replace(/\.([cm]?)js$/, ".$1ts"), context);
  }
  if (!isTypeScript(fileURLToPath(context.parentURL)) || path.extname(specifier) !== "") return null;
  for (const candidate of [`${specifier}.ts`, `${specifier}/index.ts`]) {
    try {
      return nextResolve(candidate, context);
    } catch {
      // The next candidate.
    }
  }
  return null;
}

// ---------------------------------------------------------------------------
// Type-only names in value import lists. Type stripping keeps `import { T }`
// when `T` is declared with `interface` or `type`, and ESM linking then fails
// on the missing export. A bundler drops such names; the recorder blanks them
// with spaces, which keeps every other position. A name counts as type-only
// when some TypeScript file of the package declares it as a type and none
// declares it at the top level as a value.

const TYPE_DECLARATION =
  /^[ \t]*(?:export[ \t]+)?(?:declare[ \t]+)?(?:interface[ \t]+([A-Za-z_$][\w$]*)|type[ \t]+([A-Za-z_$][\w$]*)[ \t]*[=<])/gm;
let typeOnly = null;

function packageTypeScriptFiles(directory, out = []) {
  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name.startsWith(".")) continue;
    const full = path.join(directory, entry.name);
    if (entry.isDirectory()) packageTypeScriptFiles(full, out);
    else if (isTypeScript(entry.name) && !/\.d\.[cm]?ts$/.test(entry.name)) out.push(full);
  }
  return out;
}

function topLevelValueNames(ast, names) {
  const declare = (node) => {
    if (!node) return;
    if (node.type === "VariableDeclaration") {
      for (const declarator of node.declarations) walk(declarator.id, (part) => part.type === "Identifier" && names.add(part.name));
    } else if ((node.type === "FunctionDeclaration" || node.type === "ClassDeclaration") && node.id) {
      names.add(node.id.name);
    }
  };
  for (const node of ast.body) {
    declare(node);
    if (node.type === "ExportNamedDeclaration" || node.type === "ExportDefaultDeclaration") declare(node.declaration);
  }
}

function typeOnlyNames() {
  if (typeOnly) return typeOnly;
  const types = new Set();
  const values = new Set();
  for (const file of packageTypeScriptFiles(ROOT)) {
    const original = fs.readFileSync(file, "utf8");
    for (const match of original.matchAll(TYPE_DECLARATION)) types.add(match[1] ?? match[2]);
    let executable;
    try {
      executable = stripTypeScriptTypes(original, { mode: "strip" });
    } catch {
      executable = stripTypeScriptTypes(original, { mode: "transform" });
    }
    try {
      topLevelValueNames(parse(executable, "module"), values);
    } catch {
      // Not a module; it declares no names an import list can name.
    }
  }
  typeOnly = new Set([...types].filter((name) => !values.has(name)));
  return typeOnly;
}

function blankTypeOnlySpecifiers(executable, format) {
  if (format !== "module") return executable;
  const names = typeOnlyNames();
  if (names.size === 0) return executable;
  let ast;
  try {
    ast = parse(executable, format);
  } catch {
    return executable;
  }
  const blanks = [];
  for (const node of ast.body) {
    const relativeSource = node.source && typeof node.source.value === "string" && node.source.value.startsWith(".");
    let specifiers = [];
    if (node.type === "ImportDeclaration" && relativeSource) {
      specifiers = node.specifiers.filter((spec) => spec.type === "ImportSpecifier" && names.has(spec.imported.name));
    } else if (node.type === "ExportNamedDeclaration" && !node.declaration && (relativeSource || !node.source)) {
      specifiers = node.specifiers.filter((spec) => names.has(spec.local.name));
    }
    for (const spec of specifiers) {
      // The specifier and the comma after it.
      let end = spec.end;
      while (end < executable.length && /\s/.test(executable[end])) end++;
      if (executable[end] === ",") end++;
      blanks.push([spec.start, end]);
    }
  }
  if (blanks.length === 0) return executable;
  let out = "";
  let position = 0;
  for (const [start, end] of blanks) {
    out += executable.slice(position, start) + executable.slice(start, end).replace(/[^\n\r]/g, " ");
    position = end;
  }
  return out + executable.slice(position);
}

const MODULE_SYNTAX = /^[ \t]*(?:import|export)\b/m;

// The `"type"` of the nearest package.json inside the tree, or null.
function packageType(file) {
  for (let directory = path.dirname(file); directory.startsWith(ROOT); directory = path.dirname(directory)) {
    const manifest = path.join(directory, "package.json");
    if (fs.existsSync(manifest)) return JSON.parse(fs.readFileSync(manifest, "utf8")).type ?? null;
    if (directory === ROOT) break;
  }
  return null;
}

// Node strips a TypeScript file before this hook sees it and refuses enums and
// namespaces there. The hook reads and transforms the source itself, so for
// such a file it asks Node only for the format, decided as Node decides it for
// a `.ts` file outside a `"type"` scope: module syntax makes it a module.
function loadFormat(url, context, nextLoad) {
  try {
    return nextLoad(url, context);
  } catch (error) {
    if (!url.startsWith(ROOT_URL) || !isTypeScript(url)) throw error;
    const file = fileURLToPath(url);
    let format = "commonjs";
    if (file.endsWith(".mts")) format = "module";
    else if (!file.endsWith(".cts") && MODULE_SYNTAX.test(fs.readFileSync(file, "utf8"))) format = "module";
    return nextLoad(url, { ...context, format });
  }
}

// Where the driver's imports resolve from. The package itself is looked up from
// the directory it is installed in, so a copy of it nested inside it, or a
// hoisted one further up, is never taken instead.
function driverContext(specifier, context) {
  if (!process.env.BENCH_DRIVER_AS_PACKAGE || context.parentURL !== pathToFileURL(DRIVER).href) return context;
  const modules = ROOT.lastIndexOf(`${path.sep}node_modules${path.sep}`);
  const name = ROOT.slice(modules + "/node_modules/".length).split(path.sep).join("/");
  const itself = specifier === name || specifier.startsWith(`${name}/`);
  return { ...context, parentURL: pathToFileURL(path.join(itself ? ROOT.slice(0, modules) : ROOT, "driver.mjs")).href };
}

if (!VITEST) registerHooks({
  resolve(specifier, original, nextResolve) {
    const context = driverContext(specifier, original);
    if (context !== original && original.conditions?.includes("require") && !isBuiltin(specifier)) {
      // Node resolves a `require` from the real parent, whatever a hook passes on.
      const url = pathToFileURL(createRequire(context.parentURL).resolve(specifier)).href;
      return { url, shortCircuit: true };
    }
    try {
      return nextResolve(specifier, context);
    } catch (error) {
      const parent = context.parentURL;
      if (parent && parent.startsWith(ROOT_URL) && specifier.startsWith(".")) {
        const resolved = resolveTypeScriptSibling(specifier, context, nextResolve);
        if (resolved) return resolved;
      }
      throw error;
    }
  },
  load(url, context, nextLoad) {
    if (url.startsWith(ROOT_URL) && url.endsWith(".tsx")) {
      const file = fileURLToPath(url);
      const original = fs.readFileSync(file, "utf8");
      const source = MODE === "calls" && SELECTED.has(relative(file))
        ? instrument(file, original, original, "tsx")
        : original;
      // Inject probes before compilation so every function retains its
      // source span. The emitted map takes stack positions back to TSX.
      const ts = require("/typescript");
      const result = ts.transpileModule(source, {
        fileName: file,
        compilerOptions: {
          jsx: ts.JsxEmit.React,
          target: ts.ScriptTarget.ESNext,
          module: ts.ModuleKind.ESNext,
          sourceMap: true,
        },
      });
      if (files.has(file)) files.get(file).map = new SourceMap(JSON.parse(result.sourceMapText));
      return { format: "module", source: result.outputText, shortCircuit: true };
    }
    const loaded = loadFormat(url, context, nextLoad);
    if (!url.startsWith(ROOT_URL)) return loaded;
    const file = fileURLToPath(url);
    if (!SOURCE_EXTENSIONS.has(path.extname(file))) return loaded;
    const selected = SELECTED.has(relative(file));
    const original = fs.readFileSync(file, "utf8");
    let format = loaded.format;
    if (format === "module-typescript") format = "module";
    if (format === "commonjs-typescript") format = "commonjs";
    // A `require` of a file outside any `"type"` scope reports no format, or
    // `typescript` for a `.ts` file, and leaves the choice to Node.
    if (format == null || format === "typescript") format = file.endsWith(".mjs") ? "module" : "commonjs";
    // Node then runs such a `.ts` file as a module when its syntax says so.
    // The hook decides as Node does, so type-only names are blanked on that
    // path too.
    if (
      format === "commonjs" &&
      isTypeScript(file) &&
      !file.endsWith(".cts") &&
      packageType(file) === null &&
      MODULE_SYNTAX.test(original)
    ) {
      format = "module";
    }
    let executable = original;
    let stripped = true;
    if (isTypeScript(file)) {
      try {
        executable = stripTypeScriptTypes(original, { mode: "strip" });
      } catch {
        // Enums, namespaces and parameter properties need code generation,
        // which moves every position; such a file runs but is not
        // instrumented, and its frames end attribution like driver frames.
        executable = stripTypeScriptTypes(original, { mode: "transform" });
        stripped = false;
        if (selected) transformed.add(relative(file));
      }
      executable = blankTypeOnlySpecifiers(executable, format);
    }
    if (MODE === "calls" && selected && stripped && (format === "module" || format === "commonjs")) {
      try {
        executable = instrument(file, original, executable, format);
      } catch (error) {
        failures.push({ file: relative(file), stage: "instrument", error: String(error.message) });
      }
    }
    return { format, source: executable, shortCircuit: true };
  },
});

// ---------------------------------------------------------------------------
// Instrumentation.

class FileInfo {
  constructor(file, original, executable, ast) {
    this.rel = relative(file);
    this.original = original;
    this.ast = ast;
    // Sorted insertion points in original UTF-16 offsets, with lengths.
    this.inserts = [];
    this.instrumented = executable;
    this.lineStarts = null;
    this.byteCache = new Map();
    // Original UTF-16 offset -> innermost call node there, or null.
    this.siteCache = new Map();
  }

  // UTF-16 offset in the original text -> UTF-8 byte offset.
  byte(offset) {
    let cached = this.byteCache.get(offset);
    if (cached === undefined) {
      cached = Buffer.byteLength(this.original.slice(0, offset), "utf8");
      this.byteCache.set(offset, cached);
    }
    return cached;
  }

  // 1-based line and column in the instrumented text -> original UTF-16 offset.
  originalOffset(line, column) {
    if (this.lineStarts === null) {
      this.lineStarts = [0];
      const text = this.instrumented;
      for (let i = 0; i < text.length; i += 1) {
        if (text.charCodeAt(i) === 10) this.lineStarts.push(i + 1);
      }
    }
    const position = this.lineStarts[line - 1] + column - 1;
    // Undo every insertion that starts before this point; a point inside an
    // inserted probe maps to the insertion point.
    let removed = 0;
    for (const insert of this.inserts) {
      const startInOutput = insert.at + insert.shift;
      if (startInOutput >= position) break;
      removed += Math.min(insert.length, position - startInOutput);
    }
    return position - removed;
  }
}

function parse(source, format) {
  if (VITEST || format === "tsx") {
    return require("/parser").parse(source, {
      sourceType: "module",
      plugins: ["estree", "typescript", ...(format === "tsx" ? ["jsx"] : [])],
    }).program;
  }
  return acorn.parse(source, {
    ecmaVersion: "latest",
    sourceType: format === "module" ? "module" : "script",
    allowHashBang: true,
    allowReturnOutsideFunction: format !== "module",
    allowAwaitOutsideFunction: true,
  });
}

function walk(node, visit, parent = null) {
  if (!node || typeof node.type !== "string") return;
  visit(node, parent);
  for (const key of Object.keys(node)) {
    if (key === "type" || key === "start" || key === "end") continue;
    const child = node[key];
    if (Array.isArray(child)) {
      for (const item of child) if (item && typeof item.type === "string") walk(item, visit, node);
    } else if (child && typeof child.type === "string") {
      walk(child, visit, node);
    }
  }
}

function functionName(node, parent) {
  if (node.id && node.id.name) return node.id.name;
  if (!parent) return "";
  if ((parent.type === "MethodDefinition" || parent.type === "Property" || parent.type === "PropertyDefinition") && parent.key) {
    return parent.key.name ?? parent.key.value ?? "";
  }
  if (parent.type === "VariableDeclarator" && parent.id && parent.id.name) return parent.id.name;
  if (parent.type === "AssignmentExpression" && parent.left) {
    const left = parent.left;
    if (left.type === "Identifier") return left.name;
    if (left.type === "MemberExpression" && !left.computed) return left.property.name;
  }
  return "";
}

function instrument(file, original, executable, format) {
  const ast = parse(executable, format);
  const info = new FileInfo(file, original, executable, ast);
  const inserts = [];
  walk(ast, (node, parent) => {
    if (
      node.type !== "FunctionDeclaration" &&
      node.type !== "FunctionExpression" &&
      node.type !== "ArrowFunctionExpression"
    ) {
      return;
    }
    // A method's span starts at its key, which is where analysers put it.
    const owner =
      parent && (parent.type === "MethodDefinition" || (parent.type === "Property" && (parent.method || parent.kind !== "init")))
        ? parent
        : node;
    const id = functions.length;
    functions.push({ file: info, start: owner.start, end: node.end, name: functionName(node, parent) });
    const probe = `${PROBE}(${id});`;
    if (node.body.type === "BlockStatement") {
      let at = node.body.start + 1;
      for (const statement of node.body.body) {
        if (statement.type === "ExpressionStatement" && statement.directive !== undefined) {
          at = statement.end;
        } else {
          break;
        }
      }
      inserts.push({ at, text: probe });
    } else {
      inserts.push({ at: node.body.start, text: `(${PROBE}(${id}), ` });
      inserts.push({ at: node.body.end, text: ")" });
    }
  });
  inserts.sort((a, b) => a.at - b.at);
  let output = "";
  let cursor = 0;
  let shift = 0;
  for (const insert of inserts) {
    output += executable.slice(cursor, insert.at) + insert.text;
    info.inserts.push({ at: insert.at, shift, length: insert.text.length });
    shift += insert.text.length;
    cursor = insert.at;
  }
  output += executable.slice(cursor);
  info.instrumented = output;
  files.set(file, info);
  return output;
}

// ---------------------------------------------------------------------------
// Probe.

function syntaxOf(node) {
  if (node.type === "JSXOpeningElement") return "jsx";
  if (node.type === "NewExpression") return "new";
  if (node.type === "TaggedTemplateExpression") return "tagged-template";
  const callee = node.callee;
  if (callee.type === "Identifier") return "identifier";
  if (callee.type === "Super") return "super";
  if (callee.type === "MemberExpression") {
    if (callee.object.type === "Super") return "super-member";
    return callee.computed ? "computed-member" : "member";
  }
  return "expression";
}

// The smallest call-like node whose callee region holds `offset`.
// V8 places a call whose callee is parenthesised, such as the `(0, fn)(x)`
// form that transpilers emit, at the argument list's opening parenthesis, so
// the callee region runs through closing parentheses and optional-chain
// punctuation up to and including that parenthesis (or a template's backtick).
function calleeRegionEnd(text, end) {
  let index = end;
  while (index < text.length && /[\s)?.]/.test(text[index])) index += 1;
  return text[index] === "(" || text[index] === "`" ? index : end;
}

function callSiteAt(info, offset) {
  // A test suite calls the same sites many times; each offset is searched once.
  let cached = info.siteCache.get(offset);
  if (cached === undefined) {
    cached = findCallSite(info, offset);
    info.siteCache.set(offset, cached);
  }
  return cached;
}

function findCallSite(info, offset) {
  let best = null;
  const visit = (node) => {
    if (!node || typeof node.type !== "string") return;
    if (offset < node.start || offset > node.end) return;
    if (node.type === "JSXOpeningElement" && offset <= node.name.end) best = node;
    const callee =
      node.type === "CallExpression" || node.type === "NewExpression"
        ? node.callee
        : node.type === "TaggedTemplateExpression"
          ? node.tag
          : null;
    if (
      callee &&
      offset >= node.start &&
      offset <= calleeRegionEnd(info.original, callee.end) &&
      !insideFunction(callee, offset)
    ) {
      if (!best || node.end - node.start <= best.end - best.start) best = node;
    }
    for (const key of Object.keys(node)) {
      if (key === "type" || key === "start" || key === "end") continue;
      const child = node[key];
      if (Array.isArray(child)) for (const item of child) visit(item);
      else if (child && typeof child.type === "string") visit(child);
    }
  };
  visit(info.ast);
  return best;
}

// A position inside a function written in the callee, such as the body of an
// immediately invoked function, belongs to a call in that body, never to the
// call that invokes the function.
function insideFunction(node, offset) {
  if (!node || typeof node.type !== "string") return false;
  if (offset < node.start || offset > node.end) return false;
  if (
    node.type === "FunctionExpression" ||
    node.type === "ArrowFunctionExpression" ||
    node.type === "ClassExpression"
  ) {
    return true;
  }
  for (const key of Object.keys(node)) {
    if (key === "type" || key === "start" || key === "end") continue;
    const child = node[key];
    if (Array.isArray(child)) {
      if (child.some((item) => insideFunction(item, offset))) return true;
    } else if (child && typeof child.type === "string" && insideFunction(child, offset)) {
      return true;
    }
  }
  return false;
}

function spanKey(info, start, end) {
  return `${info.rel}@${info.byte(start)}..${info.byte(end)}`;
}

function inTreeFrame(frame) {
  const name = frame.getFileName();
  if (!name) return null;
  const file = name.startsWith("file:") ? fileURLToPath(name) : name;
  return files.get(file) ?? null;
}

function isDriverFrame(frame) {
  const name = frame.getFileName();
  if (RUNTIME && name === pathToFileURL(RUNTIME).href) return false;
  return Boolean(name) && !name.startsWith("node:") && inTreeFrame(frame) === null;
}

function record(kind, site, syntax, fn) {
  const callee = `${fn.file.rel}@${fn.file.byte(fn.start)}..${fn.file.byte(fn.end)}`;
  const key = `${kind}\u0000${site}\u0000${callee}`;
  if (!edges.has(key)) edges.set(key, { kind, site, syntax, callee, callee_name: fn.name });
}

let busy = false;
globalThis[PROBE] = function enter(id) {
  entered.add(id);
  if (busy) return;
  busy = true;
  try {
    const fn = functions[id];
    const holder = {};
    const limit = Error.stackTraceLimit;
    const prepare = Error.prepareStackTrace;
    Error.stackTraceLimit = 6;
    Error.prepareStackTrace = (_, frames) => frames;
    Error.captureStackTrace(holder, enter);
    const frames = holder.stack;
    Error.prepareStackTrace = prepare;
    Error.stackTraceLimit = limit;
    // frames[0] is the callee itself.
    let runtimeBetween = false;
    for (let i = 1; i < frames.length; i += 1) {
      const frame = frames[i];
      // V8 adds the functions that wait for this one, placed at their `await`.
      // They did not call it, so the run loop is where this call came from.
      if (frame.isAsync()) break;
      const info = inTreeFrame(frame);
      if (info === null) {
        if (isDriverFrame(frame)) break;
        runtimeBetween = true;
        continue;
      }
      let line = frame.getLineNumber();
      let column = frame.getColumnNumber();
      if (VITEST) {
        // V8 sees Vite's output. First recover the injected TS/TSX, then
        // undo the probes as for untransformed JavaScript.
        const graph = globalThis.__vitest_worker__.evaluatedModules;
        const id = path.join(ROOT, info.rel);
        info.map ??= new SourceMap(graph.getModuleSourceMapById(id).map);
      }
      if (info.map) {
        const point = info.map.findEntry(line - 1, column - 1);
        if (point.originalLine == null) return;
        line = point.originalLine + 1;
        column = point.originalColumn + 1;
      }
      const offset = info.originalOffset(line, column);
      const node = callSiteAt(info, offset);
      if (node === null) {
        if (!runtimeBetween) {
          record("implicit", `${info.rel}@${info.byte(offset)}`, "implicit", fn);
          return;
        }
        break;
      }
      record(runtimeBetween ? "callback" : "call", spanKey(info, node.start, node.end), syntaxOf(node), fn);
      return;
    }
  } finally {
    busy = false;
  }
};

// ---------------------------------------------------------------------------
// Export capture.

async function exportsOf(file) {
  try {
    const value = require(file);
    if (value && value[Symbol.toStringTag] === "Module") {
      return { system: "esm", names: Object.keys(value).sort() };
    }
    const names = value !== null && (typeof value === "object" || typeof value === "function") ? Object.keys(value) : [];
    const plain = value !== null && typeof value === "object" && Object.getPrototypeOf(value) === Object.prototype;
    return { system: "cjs", names: names.sort(), whole_value: plain ? "object" : typeof value };
  } catch (requireError) {
    try {
      const namespace = await import(pathToFileURL(file).href);
      return { system: "esm", names: Object.keys(namespace).sort() };
    } catch (importError) {
      return { error: String(importError.message ?? importError).split("\n")[0] };
    }
  }
}

// ---------------------------------------------------------------------------
// Output.

export function writeCalls() {
  const order = (row) => `${row.kind}\u0000${row.site}\u0000${row.callee}`;
  // Code-unit order, independent of the host locale.
  const rows = [...edges.values()].sort((a, b) => (order(a) < order(b) ? -1 : order(a) > order(b) ? 1 : 0));
  const loaded = new Set([...files.values()].filter((info) =>
    !VITEST || globalThis.__vitest_worker__.evaluatedModules.getModuleById(path.join(ROOT, info.rel))?.evaluated
  ));
  const instrumented = [...loaded].map((info) => info.rel).sort();
  const key = (fn) => `${fn.file.rel}@${fn.file.byte(fn.start)}..${fn.file.byte(fn.end)}`;
  const enteredRows = [...entered]
    .map((id) => ({ function: key(functions[id]), name: functions[id].name }))
    .sort((a, b) => (a.function < b.function ? -1 : a.function > b.function ? 1 : 0));
  const document = {
    schema: "polint-js-bench-observed-calls-2",
    node: process.version,
    instrumented_files: instrumented,
    instrumented_functions: functions.length,
    transformed_not_instrumented: [...transformed].sort(),
    failures,
    // Driver coverage: every function entered, whether or not its caller is in the tree.
    entered_functions: enteredRows,
    edges: rows,
  };
  if (VITEST) {
    document.suite = globalThis.__vitest_worker__.filepath;
    document.functions = functions.filter((fn) => loaded.has(fn.file)).map(key);
    document.instrumented_functions = document.functions.length;
  }
  fs.writeFileSync(VITEST ? `${OUT}/${process.pid}.json` : OUT, JSON.stringify(document, null, 2) + "\n");
}

if (RUNTIME) await import(pathToFileURL(RUNTIME).href);
if (VITEST) {
  // The driver and each Vitest fork derive identical function IDs from
  // sorted, read-only originals. Only the driver writes transformed files.
  for (const rel of SELECTED) {
    const file = path.join(ROOT, rel);
    const original = fs.readFileSync(path.join("/input", rel), "utf8");
    const code = instrument(file, original, original, rel.endsWith("x") ? "tsx" : "ts");
    if (!globalThis.__vitest_worker__) fs.writeFileSync(file, code);
  }
} else if (MODE === "calls") {
  process.on("exit", writeCalls);
  const failed = (error) => {
    const file = relative(DRIVER);
    // The driver's own line, which the message does not name.
    const place = String(error?.stack).split(pathToFileURL(DRIVER).href)[1];
    const line = Number(/^:(\d+)/.exec(place ?? "")?.[1]) || undefined;
    failures.push({ file, stage: "driver", error: String(error?.message ?? error), line });
  };
  process.on("uncaughtException", failed);
  try {
    await import(pathToFileURL(DRIVER).href);
  } catch (error) {
    failed(error);
  }
} else if (MODE === "exports") {
  const result = {};
  for (const rel of [...SELECTED].sort()) result[rel] = await exportsOf(path.join(ROOT, rel));
  fs.writeFileSync(
    OUT,
    JSON.stringify(
      {
        schema: "polint-js-bench-observed-exports-1",
        node: process.version,
        transformed_not_instrumented: [...transformed].sort(),
        files: result,
      },
      null,
      2,
    ) + "\n",
  );
} else {
  throw new Error(`unknown BENCH_MODE ${MODE}`);
}
