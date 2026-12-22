function f(a) { var o = a; g(o); for (o.k in g()) g(1); }
function h(a, n) { var i = n - 1; g(i); for (a[i] of g()) g(a); }
window['x'] = [f, h];
