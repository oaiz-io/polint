// @exports read has
const values = new Map();

module.exports = {
  read(key) { // @fn read
    return values.get(key); // @external
  },
  has(key) { // @fn has
    return this.read(key) !== undefined; // @calls read
  },
};
