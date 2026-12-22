window.q = function() {
  var opts = {};
  window.s(function() { return opts; });
  window.s(function() {
    function impl() {}
    impl = {run: window.t};
    window.u(function() { return impl; });
  });
};
