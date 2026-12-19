// @exports
/** @jsx clickButton */
function save() { // @fn save
  return "saved";
}

function toolbar() { // @fn toolbar
  return <button onClick={() => save()} />; // @callback click @fn click @calls save
}

toolbar(); // @calls toolbar
