// @exports
function low(value) { // @fn low
  return value - 1;
}

function high(value) { // @fn high
  return value + 1;
}

const handlers = [low, high];

function pick(level, value) { // @fn pick
  return handlers[level](value); // @calls low high
}

pick(0, 5); // @calls pick
pick(1, 5); // @calls pick
