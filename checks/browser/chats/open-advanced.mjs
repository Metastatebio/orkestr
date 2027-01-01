// Opens "Advanced" in the chat settings. The parts above it load late and push it
// down; on a phone it then left the screen between the scroll and the click.
export async function openAdvanced(page) {
  await page.waitForFunction(() => {
    const settings = document.querySelector('.chat-settings');
    return settings?.querySelector('.background-work-settings :is([data-follow-ups], [role="alert"])') &&
      settings.querySelector('.chat-archive > *') &&
      !settings.textContent.includes('Loading');
  });
  await page.click('.chat-settings-advanced > summary');
}
