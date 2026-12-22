window.go = function() {
  var m;
  if (0) window.r(m);
  window.r(function() { m = {x: 1}; });
  window.r(m.x);
};
