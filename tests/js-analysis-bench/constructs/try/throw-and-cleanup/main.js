// @exports
function report(error) { return error; } // @fn report
function close() {} // @fn close
function run() { // @fn run
  try {
    throw 3;
  } catch (error) {
    return report(error); // @calls report
  } finally {
    close(); // @calls close
  }
}
run(); // @calls run
