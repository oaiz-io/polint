// @exports
function red() { return 1; } // @fn red
function blue() { return 2; } // @fn blue
const items = [red, blue];
for (const invoke of items) {
  invoke(); // @calls red blue
}
