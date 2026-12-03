// @exports registry roundTrip
import * as codec from "./codec.mjs";

export const registry = { codec };

export function roundTrip(value) { // @fn roundTrip
  return codec.decode(codec.encode(value)); // @calls decode encode
}

// Outside code holds the namespace object: the analysis does not model
// `Reflect.ownKeys`.
Reflect.ownKeys(registry.codec); // @external
roundTrip(1); // @calls roundTrip
