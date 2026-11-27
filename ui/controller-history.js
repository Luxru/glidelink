(() => {
  class ControllerHistoryPicker {
    constructor({ button, menu, list, count, onSelect }) {
      Object.assign(this, { button, menu, list, count, onSelect });
      this.profiles = [];
      this.items = [];
      this.signature = "";
      button.addEventListener("click", () => menu.hidden ? this.open() : this.close());
      button.addEventListener("keydown", (event) => {
        if (["ArrowDown", "ArrowUp"].includes(event.key)) {
          event.preventDefault();
          this.open(event.key === "ArrowUp" ? this.items.length - 1 : undefined);
        }
      });
      document.addEventListener("pointerdown", (event) => {
        if (!menu.hidden && !menu.contains(event.target) && !button.contains(event.target)) this.close();
      });
      document.addEventListener("scroll", (event) => {
        if (!menu.hidden && !menu.contains(event.target)) this.position();
      }, true);
      window.addEventListener("resize", () => { if (!menu.hidden) this.position(); });
      window.addEventListener("blur", () => this.close());
      document.addEventListener("rx-switch:locale", () => this.close());
    }

    update(profiles, code, { visible, disabled, language }) {
      this.profiles = profiles;
      this.code = code;
      this.button.hidden = !visible || profiles.length < 2;
      this.button.disabled = disabled;
      if (this.button.hidden || disabled) this.close();
      const signature = JSON.stringify([profiles, language]);
      if (signature !== this.signature) {
        this.signature = signature;
        this.list.replaceChildren();
        this.items = profiles.map((profile, index) => {
          const item = document.createElement("button");
          item.type = "button";
          item.className = "controller-history-option";
          item.setAttribute("role", "option");
          const label = document.createElement("span");
          label.className = "controller-history-label";
          const hostname = document.createElement("span");
          hostname.className = "controller-history-hostname";
          hostname.textContent = profile.hostname;
          const address = document.createElement("span");
          address.className = "controller-history-address";
          address.textContent = this.address(profile.pairingCode);
          label.append(hostname, address);
          const check = document.createElement("span");
          check.className = "controller-history-check";
          check.setAttribute("aria-hidden", "true");
          item.append(label, check);
          item.addEventListener("click", () => {
            if (this.button.disabled || this.button.hidden) return;
            this.close(true);
            this.onSelect(profile);
          });
          item.addEventListener("keydown", (event) => {
            let target;
            if (event.key === "ArrowDown") target = (index + 1) % this.items.length;
            if (event.key === "ArrowUp") target = (index + this.items.length - 1) % this.items.length;
            if (event.key === "Home") target = 0;
            if (event.key === "End") target = this.items.length - 1;
            if (target !== undefined) { event.preventDefault(); this.items[target].focus(); }
            if (event.key === "Escape") { event.preventDefault(); this.close(true); }
            if (event.key === "Tab") this.close(true);
          });
          this.list.append(item);
          return item;
        });
      }
      this.count.textContent = String(profiles.length);
      this.items.forEach((item, index) => item.setAttribute("aria-selected", String(profiles[index].pairingCode === code)));
      if (!this.menu.hidden) this.position();
    }

    address(code) {
      // The first five bytes of a pairing code contain its format and IPv4.
      const alphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
      let bits = 0, count = 0;
      const bytes = [];
      for (const char of code) {
        const value = alphabet.indexOf(char);
        if (value < 0) return "";
        bits = (bits << 5) | value; count += 5;
        if (count >= 8) { count -= 8; bytes.push((bits >>> count) & 255); bits &= (1 << count) - 1; }
        if (bytes.length === 5) return bytes.slice(1).join(".");
      }
      return "";
    }

    open(index) {
      if (this.button.hidden || this.button.disabled || !this.items.length) return;
      window.AppSelect?.close();
      this.menu.hidden = false;
      this.button.setAttribute("aria-expanded", "true");
      this.position();
      const selected = this.profiles.findIndex(profile => profile.pairingCode === this.code);
      this.items[index ?? Math.max(0, selected)].focus({ preventScroll: true });
    }

    close(focus = false) {
      this.menu.hidden = true;
      this.button.setAttribute("aria-expanded", "false");
      if (focus && !this.button.hidden) this.button.focus({ preventScroll: true });
    }

    position() {
      const rect = this.button.getBoundingClientRect(), margin = 10;
      const width = Math.min(320, window.innerWidth - 2 * margin);
      this.menu.style.width = `${width}px`;
      const below = window.innerHeight - rect.bottom - margin - 5;
      const above = rect.top - margin - 5;
      const upward = below < Math.min(220, this.menu.scrollHeight) && above > below;
      this.menu.style.maxHeight = `${Math.max(44, Math.min(320, upward ? above : below))}px`;
      this.menu.style.left = `${Math.max(margin, Math.min(rect.right - width, window.innerWidth - width - margin))}px`;
      this.menu.style.top = `${Math.max(margin, upward ? rect.top - this.menu.offsetHeight - 5 : rect.bottom + 5)}px`;
    }
  }
  window.ControllerHistoryPicker = ControllerHistoryPicker;
})();
