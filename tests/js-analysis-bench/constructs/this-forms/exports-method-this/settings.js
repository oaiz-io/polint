// @exports set enable
exports.set = function set(key, value) { // @fn set
  return [key, value];
};

exports.enable = function enable(key) { // @fn enable
  return this.set(key, true); // @calls set
};
