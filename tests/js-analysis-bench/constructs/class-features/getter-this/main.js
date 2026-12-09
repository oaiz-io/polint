// @exports Queue
class Queue {
  constructor() { // @fn Queue.constructor
    this.items = [];
  }

  count() { // @fn count
    return this.items.length;
  }

  get empty() { // @fn empty
    return this.count() === 0; // @calls count
  }
}

module.exports = { Queue };

// Outside code constructs the instance and reads the property: the analysis
// does not model `Reflect.construct` or `Reflect.get`.
const queue = Reflect.construct(Queue, []); // @callback Queue.constructor
Reflect.get(queue, "empty"); // @external
