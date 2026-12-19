// @exports
function tick() {} // @fn tick
function again() { return false; } // @fn again
do {
  tick(); // @calls tick
  continue;
} while (again()); // @calls again
