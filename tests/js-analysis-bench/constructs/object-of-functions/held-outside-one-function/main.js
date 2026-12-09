// @exports api run
const api = {
  step: function step() { // @fn step
    return 1;
  },
  skip: function skip() { // @fn skip
    return 0;
  },
};

function run() { // @fn run
  return api.step(); // @calls step
}

module.exports = { api, run };

// Outside code holds the object: the analysis does not model
// `Reflect.ownKeys`.
Reflect.ownKeys(api); // @external
run(); // @calls run
