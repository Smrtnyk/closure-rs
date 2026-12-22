class Shape {
  constructor(size) {
    this.size = size;
  }
  area() {
    return this.size * this.size;
  }
}
function pick(first, second) {
  let local = first ? new Shape(first) : null;
  if (!local) {
    local = second;
  }
  for (const item of [local, second]) {
    window.console.log(item.area(), item?.size, `${item}`);
  }
  return local;
}
window.result = pick(window.a, window.b);
