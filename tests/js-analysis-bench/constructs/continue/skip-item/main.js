// @exports
function accept(value) { return value; } // @fn accept
function consume(value) { return value; } // @fn consume
for (const item of [0, 1]) {
  if (!accept(item)) continue; // @calls accept
  consume(item); // @calls consume
}
