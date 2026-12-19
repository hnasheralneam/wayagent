for (const btn of document.querySelectorAll('.copy')) {
  let timer;
  btn.addEventListener('click', async () => {
    const text = document.getElementById(btn.dataset.target).innerText.trim();
    try {
      await navigator.clipboard.writeText(text);
      btn.textContent = 'copied';
      btn.setAttribute('data-done', '');
    } catch {
      btn.textContent = 'failed';
    }
    clearTimeout(timer);
    timer = setTimeout(() => {
      btn.textContent = 'copy';
      btn.removeAttribute('data-done');
    }, 1600);
  });
}
