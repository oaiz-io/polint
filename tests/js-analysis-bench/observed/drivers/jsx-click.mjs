// The construct's JSX factory plays the role of a browser dispatching a
// click. It runs synchronously so the recorder can see the registering site.
globalThis.clickButton = (tag, props) => {
  if (tag !== "button") throw new Error("Expected a button");
  props.onClick();
};
