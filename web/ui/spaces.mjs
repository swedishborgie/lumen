/** Install the workspace picker on an attached desktop stream (workspace switching needs Hyprland). */
export function installSpacesPicker(client, picker, video, closeTray) {
  const list = picker.querySelector('#spaces-list');
  const status = picker.querySelector('#spaces-status');
  let switching = false;

  function finishSwitch() {
    switching = false;
    video.inert = false;
    list.inert = false;
    picker.removeAttribute('aria-busy');
  }

  function requestList() {
    if (picker.hidden || switching) return;
    status.textContent = list.childElementCount ? '' : 'Finding spaces…';
    client.requestSpaces();
  }

  client.addEventListener('statechange', ({ detail }) => {
    picker.hidden = detail !== 'connected' || !client.spacesEnabled;
    if (picker.hidden) {
      finishSwitch();
      list.replaceChildren();
      status.textContent = '';
    } else {
      requestList();
    }
  });

  client.addEventListener('spaceschange', ({ detail }) => {
    if (detail.type === 'spaces_error') {
      finishSwitch();
      status.textContent = detail.message;
      return;
    }
    const { state, selected } = detail;
    const label = ({ name }) => /^\d+$/.test(name) ? `Desktop ${name}` : name.replace(/^special:/, '');
    const hadFocus = list.contains(document.activeElement);
    list.replaceChildren(...state.spaces.map(space => {
      const button = document.createElement('button');
      button.type = 'button';
      const name = document.createElement('span');
      name.textContent = label(space);
      const subtitle = document.createElement('small');
      subtitle.textContent = space.id === state.active ? 'Showing now' : `${space.windows} ${space.windows === 1 ? 'window' : 'windows'}`;
      button.append(name, subtitle);
      if (space.id === state.active) button.setAttribute('aria-current', 'true');
      button.addEventListener('click', () => {
        if (switching || !client.requestSpaces(space.id)) return;
        switching = true;
        video.inert = true;
        list.inert = true;
        picker.setAttribute('aria-busy', 'true');
        status.textContent = `Opening ${label(space)}…`;
      });
      return button;
    }));
    if (hadFocus && !switching) list.querySelector('[aria-current]')?.focus({ preventScroll: true });
    if (!selected && switching) return;
    status.textContent = state.spaces.length ? '' : 'No spaces found.';
    if (selected) {
      closeTray();
      const complete = () => {
        if (!switching) return;
        finishSwitch();
        video.focus({ preventScroll: true });
      };
      if (video.requestVideoFrameCallback) video.requestVideoFrameCallback(complete);
      setTimeout(complete, 400);
    }
  });
  return requestList;
}
