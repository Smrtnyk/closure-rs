/** @constructor @template {string} T */ function B(){}
/** @constructor @param {!B<number>} x */ function C(x){}
function f(){ /** @typedef {!C} */ window.opera; }
f();
