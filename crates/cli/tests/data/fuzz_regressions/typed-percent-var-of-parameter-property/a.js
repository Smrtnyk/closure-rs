window.q = function(n, x) {
  var n = {b: x};
  n = {b: 2};
  window.r(n.b);
  window.r(() => {
    n = {b: 5};
  });
};
