/**
 * Reasons in a 'bye' message that the web pages react to. Any other reason is just a sentence:
 * the page shows its waiting screen and reconnects with backoff.
 */
export const BYE_RELOAD = 'This page is out of date. Reload it.'
/** The same screen (device id) is already connected, e.g. in a second tab. */
export const BYE_DUPLICATE = 'This screen is already open in another tab or window.'
export const BYE_SHUTDOWN = 'Farscreen is closing.'
