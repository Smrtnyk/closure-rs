window.q = function() {
  var o = {a: 1};
  window.r(o);
  window.s(function() {
    function n() {}
    n = {b: 2};
    window.r(function() { return n; });
  }, o);
};
