// @exports
function send(value) { return value; } // @fn send
function payload() { return [1, 2]; } // @fn payload
const source = { send };
const copy = { ...source };
const args = [...payload(), 3]; // @calls payload
copy.send(...args); // @calls send
