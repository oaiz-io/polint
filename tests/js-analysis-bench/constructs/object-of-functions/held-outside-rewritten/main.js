// @exports hooks finish replace
const hooks = {
  done: function first() { // @fn first
    return 1;
  },
};

function replace() { // @fn replace
  hooks.done = function second() { // @fn second
    return 2;
  };
}

function finish() { // @fn finish
  return hooks.done(); // @calls first second
}

module.exports = { hooks, finish, replace };

// Outside code holds the object: the analysis does not model
// `Reflect.ownKeys`.
Reflect.ownKeys(hooks); // @external
finish(); // @calls finish
replace(); // @calls replace
finish(); // @calls finish
