// @exports
/** @jsx clickButton */
function report() { // @fn report
  return 42;
}

function toolbar() { // @fn toolbar
  const actions = {
    onClick: () => report(), // @fn handler @calls report
  };
  return <button {...actions} />; // @callback handler
}

toolbar(); // @calls toolbar
