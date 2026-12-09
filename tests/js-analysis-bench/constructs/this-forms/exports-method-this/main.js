// @exports
const settings = require("./settings"); // @external

// Outside code calls the method on the exports object: the analysis does not
// model `Reflect.apply`.
Reflect.apply(settings.enable, settings, ["trace"]); // @callback enable
