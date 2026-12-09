// @exports make check
export function make(name) { // @fn make
  return { name };
}

export function check(value) { // @fn check
  return typeof value.name === "string";
}
