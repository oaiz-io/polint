// @exports
function value() { return 3; } // @fn value
function receive(x) { return x; } // @fn receive
function read(obj) { // @fn read
  return obj?.receive?.(value()); // @calls receive value
}
read(null); // @calls read
read({ receive }); // @calls read
