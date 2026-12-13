// @exports
function first() {} // @fn first
function next() {} // @fn next
function other() {} // @fn other
function route(value) { // @fn route
  switch (value) {
    case 1:
      first(); // @calls first
    case 2:
      next(); // @calls next
      break;
    default:
      other(); // @calls other
  }
}
route(1); // @calls route
route(3); // @calls route
