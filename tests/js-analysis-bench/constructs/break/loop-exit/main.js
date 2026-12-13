// @exports
function ready() { return true; } // @fn ready
function done() {} // @fn done
while (true) {
  if (ready()) break; // @calls ready
}
done(); // @calls done
