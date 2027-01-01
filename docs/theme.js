// Light or dark: follows the system until the visitor picks one.
(function () {
    var root = document.documentElement;
    var system = matchMedia('(prefers-color-scheme: dark)');
    var saved = null;
    try { saved = localStorage.getItem('theme'); } catch (e) {}
    if (saved !== 'light' && saved !== 'dark') saved = null;

    function apply() {
        var theme = saved || (system.matches ? 'dark' : 'light');
        root.setAttribute('data-theme', theme);
        var button = document.querySelector('.theme-switch');
        if (button) {
            var label = theme === 'dark' ? 'Switch to light mode' : 'Switch to dark mode';
            button.setAttribute('aria-label', label);
            button.title = label;
        }
    }

    apply();
    system.addEventListener('change', apply);
    document.addEventListener('DOMContentLoaded', function () {
        apply();
        document.querySelector('.theme-switch').addEventListener('click', function () {
            saved = root.getAttribute('data-theme') === 'dark' ? 'light' : 'dark';
            try { localStorage.setItem('theme', saved); } catch (e) {}
            apply();
        });
    });
})();
