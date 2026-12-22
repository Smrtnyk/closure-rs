/** @param {string} s */
function wantString(s) {}

function f(n, x) {
  var n = {b: x, c: 'c'};
  n = {b: 2, c: 'd'};
  wantString(n.b);
  if (x) {
    n = {b: 3, c: 4};
    wantString(n.c);
  }
  wantString(n.c);
  return () => {
    n = {b: 5, c: 6};
    wantString(n.b);
  };
}

function g(n, x) {
  n = {b: 2};
  wantString(n.b);
  return () => {
    n = {b: 5};
  };
}

function h(x) {
  var n = {b: x};
  n = {b: 2};
  wantString(n.b);
  return () => {
    n = {b: 5};
  };
}
