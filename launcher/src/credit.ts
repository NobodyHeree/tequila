/**
 * Whose edition this is, as the launcher writes it (`.teq-credit` in tequila-ui.css).
 *
 * It is a name: nothing of it is translated. `.teq-alias` keeps the alias as its
 * owner writes it, among the capitals of the rest.
 */

/** Said whole: under the logo of the first page, and under the one of the opening film. */
export const CREDIT = '<span class="teq-credit" data-no-i18n>Powered by <b>E (alias <span class="teq-alias">3x3</span>)</b></span>'

/** By the alias alone: beside the version, where room is counted. Where there is less of it, the header keeps
 *  the alias and drops `.teq-by`, and then drops both (`fitHeader` in main.ts). */
export const CREDIT_SHORT = '<span class="teq-credit" data-no-i18n><span class="teq-by">Powered by</span><b class="teq-alias">3x3</b></span>'
