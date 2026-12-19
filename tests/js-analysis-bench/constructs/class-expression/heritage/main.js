// @exports
class Parent {}
function base() { return Parent; } // @fn base
const Child = class extends base() { // @fn Child @calls base
  run() { return 1; } // @fn run
};
const child = new Child(); // @calls Child
child.run(); // @calls run
