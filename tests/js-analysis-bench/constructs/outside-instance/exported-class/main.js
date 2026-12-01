// @exports Parser describe
class Parser {
  constructor(text) { // @fn Parser.constructor
    this.text = text;
    this.format = (token) => token.trim(); // @fn format
  }

  parse() { // @fn parse
    const first = this.peek(); // @calls peek
    return this.format(first); // @calls format
  }

  peek() { // @fn peek
    return this.text.split(",")[0];
  }
}

function describe(parser) { // @fn describe
  return parser.parse(); // @calls parse
}

module.exports = { Parser, describe };

// Outside code constructs the instance: the analysis does not model
// `Reflect.construct`.
const parser = Reflect.construct(Parser, [" a ,b"]); // @callback Parser.constructor
describe(parser); // @calls describe
