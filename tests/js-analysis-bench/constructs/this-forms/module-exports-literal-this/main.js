// @exports
const store = require("./store"); // @external

// Outside code calls the method on the exported object: the analysis does not
// model `Reflect.apply`.
Reflect.apply(store.has, store, ["key"]); // @callback has
