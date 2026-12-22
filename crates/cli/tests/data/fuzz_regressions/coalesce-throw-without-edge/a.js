function read(a) {
  var n = g(a);
  for (;;) { if (g(n)) return 1; }
  throw Error("not reached " + a + n);
}
function f(b) { for (var c = g(b);;) {} throw b + c; }
function h(b) { var c = g(b); while (true) { while (g()) break; } throw b + c; }
function k(b) { var c = g(b); for (;;) { if (g()) break; } throw b + c; }
window['x'] = [read, f, h, k];
