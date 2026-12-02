// @exports Base Derived run
function Base(name) { // @fn Base
  this.name = name;
}

Base.prototype.greet = function greet() { // @fn greet
  return "hi " + this.label(); // @calls label Derived.label
};

Base.prototype.label = function label() { // @fn label
  return this.name;
};

class Derived extends Base {
  constructor(name) { // @fn Derived.constructor
    super(name); // @calls Base
  }

  label() { // @fn Derived.label
    return "<" + super.label() + ">"; // @calls label
  }
}

function run(item) { // @fn run
  return item.greet(); // @calls greet
}

module.exports = { Base, Derived, run };

// Outside code constructs both instances: the analysis does not model
// `Reflect.construct`.
run(Reflect.construct(Base, ["a"])); // @calls run @callback Base
run(Reflect.construct(Derived, ["b"])); // @calls run @callback Derived.constructor
