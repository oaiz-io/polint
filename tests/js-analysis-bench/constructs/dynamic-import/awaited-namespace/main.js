// @exports
const moduleValue = await import("./child.js"); // @external
moduleValue.start?.(); // @calls start
