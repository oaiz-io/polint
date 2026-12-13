// @exports
/** @jsx clickButton */
function save() { // @fn save
  return "saved";
}

function toolbar() { // @fn toolbar
  return <button onClick={save} />; // @callback save
}

toolbar(); // @calls toolbar
