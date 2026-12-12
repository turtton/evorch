// The page's own script, loaded before the module that starts the UI (it is a classic script, so
// it has run when the module starts). It does one thing: make the UI's calls CSP-safe.
//
// eframe sets inline `style` attributes with `setAttribute("style", …)` on the elements it adds
// to the page (the container of embedded views). The policy of the page has no
// `'unsafe-inline'` for styles, and a `style` attribute that is *set as an attribute* is exactly
// what `style-src-attr` refuses. Assigning the same declarations through the CSSOM
// (`element.style.cssText`) is not an inline style attribute and is allowed, so the call is
// answered that way. Nothing else is touched, and the policy stays as it is.
(() => {
  const setAttribute = Element.prototype.setAttribute;
  Element.prototype.setAttribute = function (name, value) {
    if (String(name).toLowerCase() === 'style') {
      this.style.cssText = String(value);
      return;
    }
    return setAttribute.call(this, name, value);
  };
})();
