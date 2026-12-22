window.min = function(values, valueof) {
  let min;
  if (valueof === undefined) {
    for (const value of values) {
      if (value != null && (min > value || (min === undefined && value >= value))) {
        min = value;
      }
    }
  } else {
    let index = -1;
    outer: while (true) {
      for (let value of values) {
        if ((value = valueof(value, ++index, values)) != null) {
          min = value;
          continue outer;
        }
      }
      break;
    }
  }
  return min;
};
class Point { constructor(across) { this.across = across; this.down = 2 * across; } }
window.point = new Point(3).down;
