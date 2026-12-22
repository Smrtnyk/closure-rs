window.go = function() {
  var m;
  if (0) window.r(m);
  function set() { m = {x: 1}; }
  window.r(set, set);
  window.r(m.x);
};
