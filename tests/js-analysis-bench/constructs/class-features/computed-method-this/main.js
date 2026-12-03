// @exports Bag
class Bag {
  constructor(items) { // @fn Bag.constructor
    this.items = items;
  }

  list() { // @fn list
    return this.items.slice(); // @external
  }

  [Symbol.iterator]() { // @fn iterate
    return this.list()[Symbol.iterator](); // @calls list @external
  }
}

module.exports = { Bag };

// Outside code constructs the instance and iterates it: the analysis does not
// model `Reflect.construct` or `Reflect.apply`.
const bag = Reflect.construct(Bag, [[1, 2]]); // @callback Bag.constructor
Reflect.apply(bag[Symbol.iterator], bag, []); // @callback iterate
