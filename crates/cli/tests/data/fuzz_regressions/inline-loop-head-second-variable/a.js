window['f'] = function(a, s) {
  var x = a + 1;
  for (let i = 0, j = x; i < s; i++) j++;
  return x;
};
window['h'] = function(a, lo) {
  var n = a + lo;
  if (n > 5) g();
  for (let i = lo, end = n; i < end; i++) g(i);
};
