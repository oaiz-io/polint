// @exports
function makeConverters(scale) { // @fn makeConverters
  const plain = (value) => value * scale; // @fn plain
  const rounded = (value) => Math.round(value * scale); // @fn rounded @external
  return [plain, rounded];
}

const converters = makeConverters(2); // @calls makeConverters
const meter = {
  level: 1,
  convert(value) { // @fn convert
    return converters[this.level](value); // @calls rounded
  },
};

meter.convert(1.6); // @calls convert
