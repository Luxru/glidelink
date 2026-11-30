(() => {
  const EPSILON = 0.0005;
  const ALIGN_DISTANCE = 0.12;

  function overlaps(a, b) {
    return Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x) > EPSILON
      && Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y) > EPSILON;
  }

  // Project onto each screen edge, then slide along it to avoid occupied space.
  // There is no distance limit: a dropped screen must share a usable edge.
  function snap(rect, others) {
    let best = null;
    let bestDistance = Infinity;

    function consider(anchor, axis, fixed) {
      const size = axis === "x" ? "w" : "h";
      const length = rect[size];
      const start = anchor[axis];
      const end = start + anchor[size];
      // Leave a real passage instead of attaching at a single corner.
      const shared = Math.min(length, anchor[size]) * 0.2;
      const low = start - length + shared;
      const high = end - shared;
      const clamp = value => Math.max(low, Math.min(high, value));
      const at = value => ({ ...rect, ...fixed, [axis]: value });
      const free = value => !others.some(other => overlaps(at(value), other));
      const positions = [clamp(rect[axis]), low, high];
      for (const other of others) {
        positions.push(clamp(other[axis] - length), clamp(other[axis] + other[size]));
      }
      let offset = null;
      for (const value of positions) {
        if (free(value) && (offset === null || Math.abs(value - rect[axis]) < Math.abs(offset - rect[axis]))) {
          offset = value;
        }
      }
      if (offset === null) return;

      // Nearby tops, bottoms and centers align without preventing custom offsets.
      let alignment = offset;
      let alignmentDistance = ALIGN_DISTANCE;
      for (const value of [start, end - length, (start + end - length) / 2]) {
        const distance = Math.abs(value - offset);
        if (distance < alignmentDistance && value >= low && value <= high && free(value)) {
          alignment = value;
          alignmentDistance = distance;
        }
      }
      const candidate = at(alignment);
      const distance = (candidate.x - rect.x) ** 2 + (candidate.y - rect.y) ** 2;
      if (distance < bestDistance) {
        best = candidate;
        bestDistance = distance;
      }
    }

    for (const other of others) {
      consider(other, "y", { x: other.x - rect.w });
      consider(other, "y", { x: other.x + other.w });
      consider(other, "x", { y: other.y - rect.h });
      consider(other, "x", { y: other.y + other.h });
    }
    return best;
  }

  window.ScreenLayout = { snap, overlaps };
})();
