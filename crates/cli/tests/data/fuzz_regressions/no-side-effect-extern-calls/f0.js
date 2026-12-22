// Unused results of extern functions without side effects, by the shape of their declaration.
Math.sin(1);
isNaN(1);
Array.prototype.slice();
Array(3);
String.fromCharCode(65);
Object.keys({});
parseInt('1', 10);
// Not marked, or not a name of the externs.
alert(1);
Math.foo(1);
Math.sin.call(null, 1);
Array.prototype.push();
// The result is used.
alert(Math.cos(1));
function shadowed(Math, isNaN) { Math.sin(2); isNaN(2); String(2); }
shadowed(alert, alert);
function parseFloat() { alert(2); }
parseFloat('1');
