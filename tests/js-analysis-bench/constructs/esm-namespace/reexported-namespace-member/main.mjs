// @exports core build
import * as core from "./core.mjs";

export * as core from "./core.mjs";

export function build(name) { // @fn build
  const value = core.make(name); // @calls make
  return core.check(value) ? value : null; // @calls check
}

// Outside code holds the namespace object: the analysis does not model
// `Reflect.ownKeys`.
Reflect.ownKeys(core); // @external
build("a"); // @calls build
