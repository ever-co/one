import React from 'react';
import Link from '@docusaurus/Link';
import { EVER_MARK, ONE_WORD } from '../everMark';

interface LogoProps {
	className?: string;
}

/**
 * The Ever One logo: the Ever lockup, as every Ever site draws it (docs/brand/_ever-logo-lockup.md) and as the
 * headers of docs.ever.works and docs.ever.team show it:
 *
 *   figure    Ever's seven-pointed star in a 32 px box, white under the mark's gradient. It turns once in 9 s
 *             and stands still under reduced motion (`.ever-turn`, custom.css).
 *   8 px
 *   wordmark  "ever®" and the word "one" (Fira Sans Light Italic, outlined), in `currentColor`, at one unit =
 *             one CSS pixel: the "ever" letters are 15.72 px tall, as on ever.works, ever.team and ever.tech.
 *
 * One link to this site's root (a Docusaurus `Link` to `/`, so `baseUrl` is respected), like the logo of every
 * Ever docs site. The dark-theme color is pinned in custom.css (`a.ever-lockup`), because Infima's unlayered
 * `a` color outranks the Tailwind utility layer.
 */

/** The star, in a 40 × 42 box. */
const FIGURE = [
	'M0.301305 30.0417L0.581185 29.3889L4.20635 20.9338L4.20144 20.9242L0.334577 13.3102',
	'L0.0104603 12.6721L0.71239 12.4846L9.19627 10.2172L13.1922 1.54579L13.4927 0.893555L14.0859 1.31128',
	'L22.1152 6.96599L31.5808 4.42609L32.3695 4.21448L32.336 5.01473L31.9353 14.6145L39.3953 20.0675',
	'L40 20.5095L39.4223 20.9851L32.259 26.8807V26.8843L32.243 26.8973L31.9502 36.4851L31.9289 37.179',
	'L31.2344 37.0415L22.0143 35.2168L15.0316 40.6565L14.4535 41.1069L14.1245 40.4591L9.84483 32.0334',
	'L9.83811 32.0214L1.00836 30.1884L0.301305 30.0417ZM1.96323 29.1895L4.90946 22.3182L9.15843 30.6832',
	'L1.96323 29.1895ZM10.6516 30.9931L10.6745 31.0382L21.7022 33.9188L31.048 26.3458L30.7375 15.2001',
	'L30.7151 15.1837L30.7182 15.1073L21.8593 8.24458L10.05 11.2081L5.52582 20.9027L10.6516 30.9931Z',
	'M14.8657 39.2896L11.3843 32.4357L20.5803 34.8377L14.8657 39.2896ZM30.7765 35.7562L23.1683 34.2506',
	'L31.0167 27.8909L30.7765 35.7562ZM38.0756 20.5639L32.2172 25.3857L31.9583 16.0925L38.0756 20.5639Z',
	'M31.1081 5.7671L30.7787 13.6611L23.2948 7.86365L31.1081 5.7671ZM13.9812 2.67982L20.6111 7.34897',
	'L10.6813 9.84084L13.9812 2.67982ZM1.72897 13.4267L8.55107 11.6035L4.84103 19.5536L1.72897 13.4267Z',
	'M38.8031 18.0737L33.1326 6.90982L32.7945 7.07455L38.4651 18.2384L38.8031 18.0737ZM15.8809 1.53828',
	'L29.1717 4.18404L29.0965 4.54643L15.8057 1.90068L15.8809 1.53828ZM2.31222 10.6603L11.1714 2.64427',
	'L10.9153 2.37262L2.05606 10.3887L2.31222 10.6603ZM0.677161 15.1468L0.377393 27.2163L0 27.2072',
	'L0.29976 15.1379L0.677161 15.1468ZM12.6515 39.1303L2.54456 31.3383L2.3111 31.6289L12.4181 39.4208',
	'L12.6515 39.1303ZM29.3893 38.1013L17.4202 40.8246L17.3348 40.4644L29.3039 37.7409L29.3893 38.1013Z',
	'M32.8416 34.9313L38.7593 22.992L38.4196 22.8304L32.5019 34.7697L32.8416 34.9313Z',
].join('');

const WORD = ONE_WORD;

/** The wordmark's box, one unit = one pixel: wide enough for the word, tall enough for its ascenders and descenders, with the "ever" letters (0 to 15.72) in its middle. */
const WIDTH = 110.65;
const TOP = -2.89;
const HEIGHT = 21.5;

export const Logo: React.FC<LogoProps> = ({ className = '' }) => {
	return (
		<Link
			to="/"
			aria-label="Ever One docs home"
			data-logo="ever-one"
			className={`ever-lockup flex shrink-0 items-center gap-2 text-gray-900 dark:text-[#ededee] ${className}`}
		>
			<svg
				className="ever-turn h-8 w-8 shrink-0"
				width={40}
				height={42}
				viewBox="0 0 40 42"
				fill="none"
				aria-hidden="true"
				data-logo-part="figure"
				xmlns="http://www.w3.org/2000/svg"
			>
				<path fillRule="evenodd" clipRule="evenodd" d={FIGURE} fill="white" />
				<path fillRule="evenodd" clipRule="evenodd" d={FIGURE} fill="url(#ever-figure-gradient)" />
				<defs>
					<linearGradient
						id="ever-figure-gradient"
						x1="0.807175"
						y1="7.04867"
						x2="40.6148"
						y2="7.78312"
						gradientUnits="userSpaceOnUse"
					>
						<stop stopColor="#FF1CF7" />
						<stop offset={1} stopColor="#00F0FF" />
					</linearGradient>
				</defs>
			</svg>
			<svg
				className="shrink-0"
				width={WIDTH}
				height={HEIGHT}
				viewBox={`0 ${TOP} ${WIDTH} ${HEIGHT}`}
				fill="currentColor"
				aria-hidden="true"
				data-logo-part="wordmark"
				xmlns="http://www.w3.org/2000/svg"
			>
				<path fillRule="evenodd" clipRule="evenodd" d={EVER_MARK} />
				<path d={WORD} />
			</svg>
		</Link>
	);
};

export default Logo;
